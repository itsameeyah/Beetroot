//! Built-in Simple Voice Chat server (native v21 / MC 26.4.1 with legacy v20 compatibility).

pub mod crypto;
pub mod protocol;
pub mod state;
pub mod udp;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use dashmap::DashSet;
use pumpkin_config::beetroot::BeetrootVoiceChatConfig;
use pumpkin_protocol::java::client::play::CCustomPayload;
use pumpkin_util::text::TextComponent;
use subtle::ConstantTimeEq;
use tokio::sync::Notify;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::entity::player::Player;
use crate::net::DisconnectReason;
use crate::server::Server;

use self::protocol::{
    CH_ADD_CATEGORY, CH_ADD_GROUP, CH_CLIENT_STATE, CH_CREATE_GROUP, CH_JOINED_GROUP,
    CH_LEAVE_GROUP, CH_LEGACY_UPDATE_STATE, CH_REMOVE_CATEGORY, CH_REMOVE_GROUP, CH_REMOVE_STATE,
    CH_REQUEST_SECRET, CH_SECRET, CH_SET_GROUP, ClientStatePacket, CreateGroupPacket,
    JoinGroupPacket, JoinedGroupPacket, MAX_MTU_SIZE, MIN_MTU_SIZE, PlayerVoiceStateWire,
    ProtocolVersion, RequestSecretPacket, SecretPacket, VolumeCategoryWire, encode_keep_alive_into,
    encode_ping_into, encode_player_states_into, encode_remove_category_into,
    encode_remove_group_into, encode_remove_player_state_into,
};
use self::state::{
    PERM_GROUPS, PendingPing, PlayerVoiceState, VoiceConnection, VoiceGroup,
    VoiceGroupSummary, VoiceSpatialSnapshot, VoiceState, has_voice_permission,
    is_valid_category_id, is_valid_group_name, is_valid_group_password,
    register_default_permissions, unix_time_ms,
};
use self::udp::{compute_worker_count, send_encrypted_packet, spawn_workers};

/// Interval between maintenance sweep ticks (keep-alives, timeouts, ping expiry).
const SWEEP_INTERVAL: Duration = Duration::from_millis(500);

/// Timeout for `/voicechat test` UDP ping probes in milliseconds.
const PING_TEST_TIMEOUT_MS: u64 = 5000;

/// Public facade owning the built-in Simple Voice Chat UDP engine and shared state.
pub struct VoiceServer {
    /// Shared lock-free voice state, groups, categories, and spatial snapshot.
    pub state: VoiceState,
    running: Arc<AtomicBool>,
    bound_port: AtomicU16,
    shutdown_notify: Arc<Notify>,
    udp_socket: RwLock<Option<Arc<UdpSocket>>>,
    worker_handles: Mutex<Vec<JoinHandle<()>>>,
}

impl VoiceServer {
    /// Creates a new stopped [`Self`] wrapped in an [`Arc`].
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: VoiceState::new(),
            running: Arc::new(AtomicBool::new(false)),
            bound_port: AtomicU16::new(0),
            shutdown_notify: Arc::new(Notify::new()),
            udp_socket: RwLock::new(None),
            worker_handles: Mutex::new(Vec::new()),
        })
    }

    /// Starts the UDP voice engine and background maintenance sweep task.
    pub fn start(self: &Arc<Self>, server: &Arc<Server>) {
        let cfg = pumpkin_config::beetroot::get().voice_chat.clone();
        if !cfg.enabled {
            info!("Built-in voice chat is disabled in beetroot.yml");
            return;
        }
        if self.running.swap(true, Ordering::AcqRel) {
            return;
        }

        register_default_permissions(server);

        let bind_addr = resolve_bind_addr(&cfg);
        let worker_count = compute_worker_count(cfg.worker_threads);

        let (primary_socket, handles) =
            match spawn_workers(bind_addr, worker_count, &self.running, self, server) {
            Ok(res) => res,
            Err(err) => {
                self.running.store(false, Ordering::Release);
                error!("Failed to bind built-in voice chat UDP server on {bind_addr}: {err}");
                return;
            }
        };

        let actual_port = primary_socket
            .local_addr()
            .map_or(bind_addr.port(), |a| a.port());
        self.bound_port.store(actual_port, Ordering::Relaxed);

        *self
            .udp_socket
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(primary_socket);
        *self
            .worker_handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = handles;

        self.refresh_spatial_snapshot(server);
        self.spawn_sweep_task(server);

        info!(
            "Built-in Simple Voice Chat listening on {bind_addr} UDP ({worker_count} worker threads)"
        );
    }

    /// Stops all UDP worker threads and wakes the background maintenance sweep task.
    pub fn shutdown(&self) {
        if !self.running.swap(false, Ordering::AcqRel) {
            return;
        }
        self.shutdown_notify.notify_waiters();

        *self
            .udp_socket
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;

        let handles = std::mem::take(
            &mut *self
                .worker_handles
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for handle in handles {
            let _ = handle.join();
        }

        self.state.connections_by_id.clear();
        self.state.connections_by_player.clear();
        self.state.pending_logins.clear();
        self.state.pending_pings.clear();
        self.state.tcp_limiters.clear();
        self.bound_port.store(0, Ordering::Relaxed);
        for mut st in self.state.states.iter_mut() {
            st.disconnected = true;
        }
    }

    /// Synchronizes voice engine lifecycle state after `beetroot.yml` is reloaded.
    pub fn on_config_reload(self: &Arc<Self>, server: &Arc<Server>) {
        let (enabled, force_voice_chat) = {
            let cfg = pumpkin_config::beetroot::get();
            (cfg.voice_chat.enabled, cfg.voice_chat.force_voice_chat)
        };
        let is_running = self.running.load(Ordering::Acquire);
        if !enabled && is_running {
            self.shutdown();
        } else if enabled && !is_running {
            self.start(server);
        }
        if !force_voice_chat {
            self.state.pending_logins.clear();
        }
    }

    /// Returns `true` while the UDP voice engine is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Rebuilds and atomically publishes the immutable per-tick spatial snapshot.
    pub fn refresh_spatial_snapshot(&self, server: &Server) {
        let snapshot = VoiceSpatialSnapshot::build(server);
        self.state.spatial.store(Arc::new(snapshot));
    }

    /// Returns `true` if the player currently has a verified UDP voice connection.
    #[must_use]
    pub fn is_player_connected(&self, uuid: Uuid) -> bool {
        self.state
            .connections_by_player
            .get(&uuid)
            .is_some_and(|conn| conn.connected.load(Ordering::Acquire))
    }

    /// Returns the number of players with a verified UDP voice connection.
    #[must_use]
    pub fn connected_count(&self) -> usize {
        self.state
            .connections_by_player
            .iter()
            .filter(|entry| entry.connected.load(Ordering::Acquire))
            .count()
    }

    /// Returns a summary of the voice group the player currently belongs to, if any.
    #[must_use]
    pub fn player_group(&self, uuid: Uuid) -> Option<VoiceGroupSummary> {
        let group_id = self.state.states.get(&uuid)?.group?;
        self.state.groups.get(&group_id).map(|g| g.to_summary())
    }

    /// Looks up a voice group by UUID string or case-insensitive name.
    #[must_use]
    pub fn find_group_by_name_or_id(&self, query: &str) -> Option<VoiceGroupSummary> {
        self.state.find_group_by_name_or_id(query)
    }

    /// Initializes voice state for a newly joined player.
    pub fn on_player_join(&self, player: &Arc<Player>, server: &Arc<Server>) {
        if !self.is_running() {
            return;
        }
        let uuid = player.gameprofile.id;
        let name = player.gameprofile.name.clone();
        let entry = self
            .state
            .states
            .entry(uuid)
            .or_insert_with(|| PlayerVoiceState::new(uuid, name));
        let wire = entry.to_wire();
        drop(entry);

        let cfg = pumpkin_config::beetroot::get();
        if cfg.voice_chat.force_voice_chat {
            let deadline = unix_time_ms().saturating_add(cfg.voice_chat.login_timeout_ms);
            self.state.pending_logins.insert(uuid, deadline);
        }

        self.broadcast_player_state(&wire, server);
    }

    /// Cleans up connections, group membership, and state when a player disconnects.
    pub fn on_player_leave(&self, player: &Player, server: &Server) {
        let uuid = player.gameprofile.id;
        self.state.pending_logins.remove(&uuid);
        self.state
            .pending_pings
            .retain(|_, ping| ping.requester_uuid != uuid && ping.target_uuid != uuid);
        self.state.tcp_limiters.remove(&uuid);

        if let Some((_, conn)) = self.state.connections_by_player.remove(&uuid) {
            self.state.connections_by_id.remove(&conn.connection_id);
        }

        if let Some((_, st)) = self.state.states.remove(&uuid)
            && let Some(group_id) = st.group
        {
            self.remove_member_from_group(uuid, group_id, server);
        }

        let mut buf = Vec::with_capacity(16);
        encode_remove_player_state_into(uuid, &mut buf);
        self.broadcast_raw_channel(CH_REMOVE_STATE, &buf, server);
    }

    /// Handles an incoming Simple Voice Chat TCP custom payload packet.
    pub fn handle_custom_payload(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        channel: &str,
        data: &[u8],
    ) {
        if !self.is_running() {
            return;
        }
        let cfg = pumpkin_config::beetroot::get().voice_chat.clone();
        if !cfg.enabled {
            return;
        }

        let uuid = player.gameprofile.id;
        let allowed = self
            .state
            .tcp_limiters
            .entry(uuid)
            .or_default()
            .try_consume(cfg.tcp_rate_limit_per_sec);
        if !allowed {
            debug!("Rate-limited voice TCP payload on {channel} for {uuid}");
            return;
        }

        match channel {
            CH_REQUEST_SECRET => self.handle_request_secret(player, data, &cfg),
            CH_CLIENT_STATE => self.handle_client_state(player, server, ProtocolVersion::V21, data),
            CH_LEGACY_UPDATE_STATE => {
                self.handle_client_state(player, server, ProtocolVersion::V20, data);
            }
            CH_CREATE_GROUP => self.handle_create_group(player, server, data, &cfg),
            CH_SET_GROUP => self.handle_set_group(player, server, data, &cfg),
            CH_LEAVE_GROUP => self.handle_leave_group(player, server),
            _ => {}
        }
    }

    /// Joins `player` to the specified group, validating permissions and password.
    pub fn join_group_by_id(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        group_id: Uuid,
        password: Option<&str>,
    ) -> Result<String, &'static str> {
        let cfg = pumpkin_config::beetroot::get().voice_chat.clone();
        if !cfg.groups_enabled {
            return Err("Voice chat groups are disabled on this server.");
        }
        let uuid = player.gameprofile.id;
        if !self.is_player_connected(uuid) {
            return Err("Voice chat is not connected.");
        }
        if !has_voice_permission(server, uuid, player.permission_lvl.load(), PERM_GROUPS) {
            return Err("You do not have permission to join voice groups.");
        }

        let (group_name, expected_password) = {
            let group = self
                .state
                .groups
                .get(&group_id)
                .ok_or("Voice group not found.")?;
            (group.name.clone(), group.password.clone())
        };

        if let Some(expected) = expected_password.as_deref() {
            let provided = password.unwrap_or("");
            if !constant_time_eq_str(expected, provided) {
                send_joined_group(player, None, true);
                return Err("Incorrect voice group password.");
            }
        }

        if !self.move_player_to_group(player, server, group_id) {
            return Err("Voice group not found.");
        }
        Ok(group_name)
    }

    /// Removes `player` from their current voice group, if any.
    pub fn leave_group(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
    ) -> Result<String, &'static str> {
        let uuid = player.gameprofile.id;
        let old_group = {
            let mut st = self
                .state
                .states
                .get_mut(&uuid)
                .ok_or("You are not in a voice group.")?;
            let old = st.group.take().ok_or("You are not in a voice group.")?;
            let wire = st.to_wire();
            drop(st);
            self.broadcast_player_state(&wire, server);
            old
        };

        let group_name = self
            .state
            .groups
            .get(&old_group)
            .map_or_else(|| old_group.to_string(), |g| g.name.clone());
        self.remove_member_from_group(uuid, old_group, server);
        send_joined_group(player, None, false);
        Ok(group_name)
    }

    /// Sends an encrypted UDP ping probe to `target` and reports RTT to `requester`.
    pub fn send_ping_test(
        &self,
        requester: &Arc<Player>,
        target: &Arc<Player>,
        _server: &Arc<Server>,
    ) -> Result<(), &'static str> {
        let socket = self
            .udp_socket
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or("Voice chat UDP server is not running.")?;
        let target_uuid = target.gameprofile.id;
        let target_conn = self
            .state
            .connections_by_player
            .get(&target_uuid)
            .filter(|conn| conn.connected.load(Ordering::Acquire))
            .map(|conn| Arc::clone(&conn))
            .ok_or("Target player is not connected to voice chat.")?;

        let ping_id = Uuid::new_v4();
        let now = unix_time_ms();
        self.state.pending_pings.insert(
            ping_id,
            PendingPing {
                requester_uuid: requester.gameprofile.id,
                target_uuid,
                sent_at_ms: now,
                timeout_at_ms: now.saturating_add(PING_TEST_TIMEOUT_MS),
            },
        );

        let mut plain_buf = Vec::with_capacity(32);
        let mut enc_buf = Vec::with_capacity(64);
        let mut wire_buf = Vec::with_capacity(80);
        encode_ping_into(ping_id, now as i64, &mut plain_buf);
        send_encrypted_packet(&socket, &target_conn, &plain_buf, &mut enc_buf, &mut wire_buf);
        Ok(())
    }

    /// Sends a chat invitation to `target` for `inviter`'s current voice group.
    pub fn invite_player(
        &self,
        inviter: &Arc<Player>,
        target: &Arc<Player>,
    ) -> Result<String, &'static str> {
        let group_id = self
            .state
            .states
            .get(&inviter.gameprofile.id)
            .and_then(|st| st.group)
            .ok_or("You are not in a voice group.")?;
        let (group_name, has_password) = {
            let group = self
                .state
                .groups
                .get(&group_id)
                .ok_or("Voice group not found.")?;
            (group.name.clone(), group.password.is_some())
        };
        if !self.is_player_connected(target.gameprofile.id) {
            return Err("That player is not connected to voice chat.");
        }

        let hint = if has_password {
            format!(
                "{} invited you to voice group \"{group_name}\" (password required): /voicechat join {group_id} <password>",
                inviter.gameprofile.name
            )
        } else {
            format!(
                "{} invited you to voice group \"{group_name}\": /voicechat join {group_id}",
                inviter.gameprofile.name
            )
        };
        target.send_system_message(&TextComponent::text(hint));
        Ok(group_name)
    }

    /// Registers a custom volume category and broadcasts it to all connected clients.
    pub fn add_category(&self, category: VolumeCategoryWire, server: &Arc<Server>) {
        if !is_valid_category_id(&category.id) {
            warn!("Ignoring voice volume category with invalid ID: {}", category.id);
            return;
        }
        let mut v21_buf = Vec::with_capacity(128);
        let mut v20_buf = Vec::with_capacity(128);
        category.encode_into(ProtocolVersion::V21, &mut v21_buf);
        category.encode_into(ProtocolVersion::V20, &mut v20_buf);
        self.state.categories.insert(category.id.clone(), category);

        for entry in &self.state.connections_by_player {
            if !entry.connected.load(Ordering::Acquire) {
                continue;
            }
            if let Some(player) = server.get_player_by_uuid(*entry.key()) {
                let payload = match entry.compat_version {
                    ProtocolVersion::V21 => &v21_buf,
                    ProtocolVersion::V20 => &v20_buf,
                };
                player.try_send_client_packet(&CCustomPayload::new(CH_ADD_CATEGORY, payload));
            }
        }
    }

    /// Removes a custom volume category and notifies all connected clients.
    pub fn remove_category(&self, id: &str, server: &Arc<Server>) {
        if self.state.categories.remove(id).is_none() {
            return;
        }
        let mut buf = Vec::with_capacity(32);
        encode_remove_category_into(id, &mut buf);
        self.broadcast_raw_channel(CH_REMOVE_CATEGORY, &buf, server);
    }

    /// Finalizes state synchronization over TCP once a player's UDP handshake succeeds.
    pub(crate) fn on_udp_connected(
        &self,
        player_uuid: Uuid,
        connection_id: Uuid,
        server: &Arc<Server>,
    ) {
        let Some(conn) = self
            .state
            .connections_by_player
            .get(&player_uuid)
            .filter(|c| c.connection_id == connection_id)
            .map(|c| Arc::clone(&c))
        else {
            return;
        };
        self.state.pending_logins.remove(&player_uuid);
        let ver = conn.compat_version;

        let wire = {
            let Some(mut st) = self.state.states.get_mut(&player_uuid) else {
                return;
            };
            st.disconnected = false;
            st.to_wire()
        };

        if let Some(player) = server.get_player_by_uuid(player_uuid) {
            self.send_initial_sync(&player, ver);
        }
        self.broadcast_player_state(&wire, server);
    }

    fn send_initial_sync(&self, player: &Player, ver: ProtocolVersion) {
        let states: Vec<PlayerVoiceStateWire> = self
            .state
            .states
            .iter()
            .map(|entry| entry.to_wire())
            .collect();
        let mut states_buf = Vec::with_capacity(states.len().saturating_mul(48) + 4);
        encode_player_states_into(&states, ver, &mut states_buf);
        player.try_send_client_packet(&CCustomPayload::new(ver.states_channel(), &states_buf));

        let mut buf = Vec::with_capacity(128);
        for group in &self.state.groups {
            buf.clear();
            group.to_wire().encode_into(&mut buf);
            player.try_send_client_packet(&CCustomPayload::new(CH_ADD_GROUP, &buf));
        }
        for category in &self.state.categories {
            buf.clear();
            category.encode_into(ver, &mut buf);
            player.try_send_client_packet(&CCustomPayload::new(CH_ADD_CATEGORY, &buf));
        }
    }

    fn handle_request_secret(
        &self,
        player: &Arc<Player>,
        data: &[u8],
        cfg: &BeetrootVoiceChatConfig,
    ) {
        let Ok(req) = RequestSecretPacket::decode(data) else {
            return;
        };
        let Some(ver) = ProtocolVersion::from_compatibility_version(
            req.compatibility_version,
            cfg.backwards_compatibility,
        ) else {
            debug!(
                "Player {} requested unsupported voice compatibility version {}",
                player.gameprofile.name, req.compatibility_version
            );
            return;
        };

        let uuid = player.gameprofile.id;
        let connection_id = Uuid::new_v4();
        let conn = Arc::new(VoiceConnection::new(uuid, connection_id, ver));
        let secret = *conn.cipher.secret();

        if let Some(prev) = self.state.connections_by_player.insert(uuid, conn.clone()) {
            self.state.connections_by_id.remove(&prev.connection_id);
        }
        self.state.connections_by_id.insert(connection_id, conn);
        self.state
            .states
            .entry(uuid)
            .or_insert_with(|| PlayerVoiceState::new(uuid, player.gameprofile.name.clone()));

        let bound_port = self.bound_port.load(Ordering::Relaxed);
        let advertised_port = if bound_port != 0 {
            bound_port
        } else {
            cfg.port
        };

        let secret_packet = SecretPacket {
            secret,
            connection_id,
            server_port: i32::from(advertised_port),
            player_uuid: uuid,
            codec: cfg.codec_ordinal(),
            mtu_size: cfg.mtu_size.clamp(MIN_MTU_SIZE, MAX_MTU_SIZE),
            voice_chat_distance: cfg.max_voice_distance,
            keep_alive: cfg.keep_alive_ms,
            groups_enabled: cfg.groups_enabled,
            voice_host: cfg.voice_host.clone(),
            allow_recording: cfg.allow_recording,
        };
        let mut buf = Vec::with_capacity(128);
        secret_packet.encode_into(ver, &mut buf);
        player.try_send_client_packet(&CCustomPayload::new(CH_SECRET, &buf));
    }

    fn handle_client_state(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        ver: ProtocolVersion,
        data: &[u8],
    ) {
        let Ok(pkt) = ClientStatePacket::decode(ver, data) else {
            return;
        };
        let uuid = player.gameprofile.id;
        let Some(mut st) = self.state.states.get_mut(&uuid) else {
            return;
        };
        if let Some(muted) = pkt.muted {
            st.muted = muted;
        }
        st.disabled = pkt.disabled;
        let wire = st.to_wire();
        drop(st);
        self.broadcast_player_state(&wire, server);
    }

    fn handle_create_group(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        data: &[u8],
        cfg: &BeetrootVoiceChatConfig,
    ) {
        if !cfg.groups_enabled {
            return;
        }
        let uuid = player.gameprofile.id;
        if !self.is_player_connected(uuid)
            || !has_voice_permission(server, uuid, player.permission_lvl.load(), PERM_GROUPS)
        {
            return;
        }
        let Ok(pkt) = CreateGroupPacket::decode(data) else {
            return;
        };
        if !is_valid_group_name(&pkt.name) {
            return;
        }
        if let Some(password) = pkt.password.as_deref()
            && !is_valid_group_password(password)
        {
            return;
        }

        let group_id = Uuid::new_v4();
        let group = VoiceGroup {
            id: group_id,
            name: pkt.name,
            password: pkt.password,
            persistent: false,
            hidden: false,
            group_type: pkt.group_type,
        };
        let mut buf = Vec::with_capacity(64);
        group.to_wire().encode_into(&mut buf);
        self.state
            .group_members
            .insert(group_id, DashSet::default());
        self.state.groups.insert(group_id, group);
        self.broadcast_raw_channel(CH_ADD_GROUP, &buf, server);
        if !self.move_player_to_group(player, server, group_id)
            && self
                .state
                .group_members
                .remove_if(&group_id, |_, members| members.is_empty())
                .is_some()
        {
            self.state.groups.remove(&group_id);
            let mut remove_buf = Vec::with_capacity(16);
            encode_remove_group_into(group_id, &mut remove_buf);
            self.broadcast_raw_channel(CH_REMOVE_GROUP, &remove_buf, server);
        }
    }

    fn handle_set_group(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        data: &[u8],
        cfg: &BeetrootVoiceChatConfig,
    ) {
        if !cfg.groups_enabled {
            return;
        }
        let Ok(pkt) = JoinGroupPacket::decode(data) else {
            return;
        };
        let _ = self.join_group_by_id(player, server, pkt.group_id, pkt.password.as_deref());
    }

    fn handle_leave_group(&self, player: &Arc<Player>, server: &Arc<Server>) {
        let _ = self.leave_group(player, server);
    }

    fn move_player_to_group(&self, player: &Player, server: &Arc<Server>, group_id: Uuid) -> bool {
        let uuid = player.gameprofile.id;
        if !self.state.groups.contains_key(&group_id) {
            return false;
        }
        let old_group = {
            let Some(mut st) = self.state.states.get_mut(&uuid) else {
                return false;
            };
            let prev = st.group.replace(group_id);
            let wire = st.to_wire();
            drop(st);
            self.broadcast_player_state(&wire, server);
            prev
        };

        if let Some(prev_id) = old_group
            && prev_id != group_id
        {
            self.remove_member_from_group(uuid, prev_id, server);
        }

        let inserted = self.state.groups.contains_key(&group_id)
            && self.state.group_members.get(&group_id).is_some_and(|members| {
                let still_in_group = self
                    .state
                    .states
                    .get(&uuid)
                    .is_some_and(|s| s.group == Some(group_id));
                if still_in_group {
                    members.insert(uuid);
                }
                still_in_group
            });
        if !inserted {
            if let Some(mut st) = self.state.states.get_mut(&uuid)
                && st.group == Some(group_id)
            {
                st.group = None;
                let wire = st.to_wire();
                drop(st);
                self.broadcast_player_state(&wire, server);
            }
            return false;
        }

        send_joined_group(player, Some(group_id), false);
        true
    }

    fn remove_member_from_group(&self, player_uuid: Uuid, group_id: Uuid, server: &Server) {
        let now_empty = self
            .state
            .group_members
            .get(&group_id)
            .is_some_and(|members| {
                members.remove(&player_uuid);
                members.is_empty()
            });

        if now_empty {
            let should_remove = self
                .state
                .groups
                .get(&group_id)
                .is_some_and(|group| !group.persistent);
            if should_remove
                && self
                    .state
                    .group_members
                    .remove_if(&group_id, |_, members| members.is_empty())
                    .is_some()
            {
                self.state.groups.remove(&group_id);
                let mut buf = Vec::with_capacity(16);
                encode_remove_group_into(group_id, &mut buf);
                self.broadcast_raw_channel(CH_REMOVE_GROUP, &buf, server);
            }
        }
    }

    fn broadcast_player_state(&self, wire: &PlayerVoiceStateWire, server: &Server) {
        let mut v21_buf = Vec::with_capacity(64);
        let mut v20_buf = Vec::with_capacity(64);
        wire.encode_into(ProtocolVersion::V21, &mut v21_buf);
        wire.encode_into(ProtocolVersion::V20, &mut v20_buf);

        for entry in &self.state.connections_by_player {
            if !entry.connected.load(Ordering::Acquire) {
                continue;
            }
            if let Some(player) = server.get_player_by_uuid(*entry.key()) {
                let payload = match entry.compat_version {
                    ProtocolVersion::V21 => &v21_buf,
                    ProtocolVersion::V20 => &v20_buf,
                };
                player.try_send_client_packet(&CCustomPayload::new(
                    entry.compat_version.state_channel(),
                    payload,
                ));
            }
        }
    }

    fn broadcast_raw_channel(&self, channel: &str, data: &[u8], server: &Server) {
        for entry in &self.state.connections_by_player {
            if !entry.connected.load(Ordering::Acquire) {
                continue;
            }
            if let Some(player) = server.get_player_by_uuid(*entry.key()) {
                player.try_send_client_packet(&CCustomPayload::new(channel, data));
            }
        }
    }

    fn spawn_sweep_task(self: &Arc<Self>, server: &Arc<Server>) {
        let voice_server = self.clone();
        let server_clone = server.clone();
        let notify = self.shutdown_notify.clone();
        server.spawn_task(async move {
            let mut keep_alive_plain = Vec::with_capacity(4);
            encode_keep_alive_into(&mut keep_alive_plain);
            let mut enc_buf = Vec::with_capacity(64);
            let mut wire_buf = Vec::with_capacity(80);

            while voice_server.running.load(Ordering::Acquire) {
                tokio::select! {
                    () = notify.notified() => break,
                    () = tokio::time::sleep(SWEEP_INTERVAL) => {}
                }
                if !voice_server.running.load(Ordering::Acquire) {
                    break;
                }
                voice_server.run_maintenance_sweep(
                    &server_clone,
                    &keep_alive_plain,
                    &mut enc_buf,
                    &mut wire_buf,
                );
            }
        });
    }

    fn run_maintenance_sweep(
        &self,
        server: &Arc<Server>,
        keep_alive_plain: &[u8],
        enc_buf: &mut Vec<u8>,
        wire_buf: &mut Vec<u8>,
    ) {
        let cfg = pumpkin_config::beetroot::get().voice_chat.clone();
        let now = unix_time_ms();
        let keep_alive_interval = u64::try_from(cfg.keep_alive_ms.max(100)).unwrap_or(1000);
        let timeout_ms = keep_alive_interval.saturating_mul(10);
        let socket = self
            .udp_socket
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();

        let mut timed_out: Vec<(Uuid, Uuid)> = Vec::new();
        for entry in &self.state.connections_by_player {
            let conn = entry.value();
            if !conn.connected.load(Ordering::Acquire) {
                continue;
            }
            let last_seen = conn.last_keep_alive_ms.load(Ordering::Relaxed);
            if now.saturating_sub(last_seen) > timeout_ms {
                timed_out.push((conn.player_uuid, conn.connection_id));
                continue;
            }
            if let Some(ref udp) = socket {
                let last_sent = conn.last_sent_keep_alive_ms.load(Ordering::Relaxed);
                if now.saturating_sub(last_sent) >= keep_alive_interval {
                    conn.last_sent_keep_alive_ms.store(now, Ordering::Relaxed);
                    send_encrypted_packet(udp, conn, keep_alive_plain, enc_buf, wire_buf);
                }
            }
        }

        for (uuid, conn_id) in timed_out {
            self.disconnect_timed_out_client(uuid, conn_id, server);
        }

        let expired_ping_ids: Vec<Uuid> = self
            .state
            .pending_pings
            .iter()
            .filter(|entry| now >= entry.timeout_at_ms)
            .map(|entry| *entry.key())
            .collect();
        for ping_id in expired_ping_ids {
            if let Some((_, removed)) = self.state.pending_pings.remove(&ping_id)
                && let Some(requester) = server.get_player_by_uuid(removed.requester_uuid)
            {
                requester.send_system_message(&TextComponent::text(
                    "Voice chat ping timed out (no UDP response).",
                ));
            }
        }

        if cfg.force_voice_chat {
            let expired_logins: Vec<Uuid> = self
                .state
                .pending_logins
                .iter()
                .filter(|entry| now >= *entry.value())
                .map(|entry| *entry.key())
                .collect();
            for uuid in expired_logins {
                self.state.pending_logins.remove(&uuid);
                if !self.is_player_connected(uuid)
                    && let Some(player) = server.get_player_by_uuid(uuid)
                {
                    player.kick(
                        DisconnectReason::Kicked,
                        &TextComponent::text(
                            "This server requires Simple Voice Chat to be installed and connected.",
                        ),
                    );
                }
            }
        }
    }

    fn disconnect_timed_out_client(
        &self,
        uuid: Uuid,
        timed_out_conn_id: Uuid,
        server: &Arc<Server>,
    ) {
        let Some((_, conn)) = self
            .state
            .connections_by_player
            .remove_if(&uuid, |_, c| c.connection_id == timed_out_conn_id)
        else {
            return;
        };
        conn.connected.store(false, Ordering::Release);
        self.state.connections_by_id.remove(&conn.connection_id);
        let wire = {
            let Some(mut st) = self.state.states.get_mut(&uuid) else {
                return;
            };
            st.disconnected = true;
            st.to_wire()
        };
        self.broadcast_player_state(&wire, server);
        debug!("Disconnected timed-out voice chat client {uuid}");
    }
}

fn send_joined_group(player: &Player, group_id: Option<Uuid>, wrong_password: bool) {
    let mut buf = Vec::with_capacity(20);
    JoinedGroupPacket {
        group_id,
        wrong_password,
    }
    .encode_into(&mut buf);
    player.try_send_client_packet(&CCustomPayload::new(CH_JOINED_GROUP, &buf));
}

fn resolve_bind_addr(cfg: &BeetrootVoiceChatConfig) -> SocketAddr {
    let ip = if cfg.bind_address.trim().is_empty() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else if let Ok(parsed) = cfg.bind_address.trim().parse::<IpAddr>() {
        parsed
    } else {
        warn!(
            "Invalid voice-chat.bind-address '{}', falling back to 0.0.0.0",
            cfg.bind_address
        );
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    };
    SocketAddr::new(ip, cfg.port)
}

fn constant_time_eq_str(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}
