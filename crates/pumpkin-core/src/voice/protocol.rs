//! Byte-for-byte wire protocol codecs for Simple Voice Chat v21 (2.7.x / MC 26.4.1)
//! and legacy v20 (2.6.x).

use uuid::Uuid;

use super::crypto::{NONCE_SIZE, SECRET_SIZE};

/// Compatibility version for Simple Voice Chat 2.7.x (MC 26.4.1).
pub const COMPAT_V21: i32 = 21;

/// Compatibility version for Simple Voice Chat 2.6.x.
pub const COMPAT_V20: i32 = 20;

/// Leading magic byte on every Simple Voice Chat UDP datagram.
pub const UDP_MAGIC_BYTE: u8 = 0xFF;

/// Maximum encrypted UDP payload length accepted by Simple Voice Chat.
pub const MAX_UDP_ENCRYPTED_LEN: usize = 2048;

/// Maximum encoded Opus frame length in bytes.
pub const MAX_OPUS_PAYLOAD_LEN: usize = 1275;

/// Maximum length in UTF-16 code units of a group name.
pub const MAX_GROUP_NAME_LEN: usize = 24;

/// Maximum length in UTF-16 code units of a group password.
pub const MAX_GROUP_PASSWORD_LEN: usize = 256;

/// Maximum length in UTF-16 code units of a volume category ID or name.
pub const MAX_CATEGORY_ID_LEN: usize = 16;

/// Maximum length in UTF-16 code units of a player name in v21 `PlayerState`.
pub const MAX_PLAYER_NAME_LEN: usize = 256;

/// Maximum length in UTF-16 code units of a general Minecraft `FriendlyByteBuf` string.
pub const MAX_DEFAULT_STRING_LEN: usize = 32767;

/// Number of `i32` pixels in a 16×16 volume category icon.
pub const CATEGORY_ICON_PIXELS: usize = 16 * 16;

/// Minimum allowed MTU size reported in `SecretPacket`.
pub const MIN_MTU_SIZE: i32 = 512;

/// Maximum allowed MTU size reported in `SecretPacket`.
pub const MAX_MTU_SIZE: i32 = 2048;

/// Special connection UUID used by unencrypted `PING_V1` UDP probes.
pub const PING_V1_UUID: Uuid = Uuid::from_u128(0x58bc_9ae9_c7a8_45e4_a11c_efbb_6719_9425);

/// Size in bytes of an unencrypted `PING_V1` payload (`UUID` + `i64` timestamp).
pub const PING_V1_PAYLOAD_SIZE: usize = 24;

/// Sound packet flag: speaker is whispering.
pub const SOUND_FLAG_WHISPER: u8 = 0b01;

/// Sound packet flag: trailing volume category ID string is present.
pub const SOUND_FLAG_HAS_CATEGORY: u8 = 0b10;

/// UDP packet type ID for `MicPacket`.
pub const UDP_PKT_MIC: u8 = 0x01;
/// UDP packet type ID for `PlayerSoundPacket`.
pub const UDP_PKT_PLAYER_SOUND: u8 = 0x02;
/// UDP packet type ID for `GroupSoundPacket`.
pub const UDP_PKT_GROUP_SOUND: u8 = 0x03;
/// UDP packet type ID for `LocationSoundPacket`.
pub const UDP_PKT_LOCATION_SOUND: u8 = 0x04;
/// UDP packet type ID for `AuthenticatePacket`.
pub const UDP_PKT_AUTHENTICATE: u8 = 0x05;
/// UDP packet type ID for `AuthenticateAckPacket`.
pub const UDP_PKT_AUTHENTICATE_ACK: u8 = 0x06;
/// UDP packet type ID for `PingPacket`.
pub const UDP_PKT_PING: u8 = 0x07;
/// UDP packet type ID for `KeepAlivePacket`.
pub const UDP_PKT_KEEP_ALIVE: u8 = 0x08;
/// UDP packet type ID for `ConnectionCheckPacket`.
pub const UDP_PKT_CONNECTION_CHECK: u8 = 0x09;
/// UDP packet type ID for `ConnectionCheckAckPacket`.
pub const UDP_PKT_CONNECTION_CHECK_ACK: u8 = 0x0A;

/// TCP custom payload channel: client → server secret request.
pub const CH_REQUEST_SECRET: &str = "voicechat:request_secret";
/// TCP custom payload channel: server → client secret response.
pub const CH_SECRET: &str = "voicechat:secret";
/// TCP custom payload channel (v21): client → server mute/disable update.
pub const CH_CLIENT_STATE: &str = "voicechat:client_state";
/// TCP custom payload channel (v20): client → server disable update.
pub const CH_LEGACY_UPDATE_STATE: &str = "voicechat:update_state";
/// TCP custom payload channel (v21): server → client single player state.
pub const CH_STATE: &str = "voicechat:state";
/// TCP custom payload channel (v20): server → client single player state.
pub const CH_LEGACY_STATE: &str = "voicechat:player_state";
/// TCP custom payload channel (v21): server → client bulk player states.
pub const CH_STATES: &str = "voicechat:states";
/// TCP custom payload channel (v20): server → client bulk player states.
pub const CH_LEGACY_STATES: &str = "voicechat:player_states";
/// TCP custom payload channel: server → client remove player state.
pub const CH_REMOVE_STATE: &str = "voicechat:remove_state";
/// TCP custom payload channel: server → client add group.
pub const CH_ADD_GROUP: &str = "voicechat:add_group";
/// TCP custom payload channel: server → client remove group.
pub const CH_REMOVE_GROUP: &str = "voicechat:remove_group";
/// TCP custom payload channel: client → server create group.
pub const CH_CREATE_GROUP: &str = "voicechat:create_group";
/// TCP custom payload channel: client → server join group.
pub const CH_SET_GROUP: &str = "voicechat:set_group";
/// TCP custom payload channel: server → client joined group response.
pub const CH_JOINED_GROUP: &str = "voicechat:joined_group";
/// TCP custom payload channel: client → server leave group.
pub const CH_LEAVE_GROUP: &str = "voicechat:leave_group";
/// TCP custom payload channel: server → client add volume category.
pub const CH_ADD_CATEGORY: &str = "voicechat:add_category";
/// TCP custom payload channel: server → client remove volume category.
pub const CH_REMOVE_CATEGORY: &str = "voicechat:remove_category";

/// Negotiated Simple Voice Chat protocol version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolVersion {
    /// Legacy Simple Voice Chat 2.6.x (compatibility version 20).
    V20,
    /// Native Simple Voice Chat 2.7.x / MC 26.4.1 (compatibility version 21).
    V21,
}

impl ProtocolVersion {
    /// Returns the numeric compatibility version.
    #[must_use]
    pub const fn compatibility_version(self) -> i32 {
        match self {
            Self::V20 => COMPAT_V20,
            Self::V21 => COMPAT_V21,
        }
    }

    /// Maps a client's requested compatibility version to a supported [`Self`].
    #[must_use]
    pub const fn from_compatibility_version(ver: i32, backwards_compatibility: bool) -> Option<Self> {
        match ver {
            COMPAT_V21 => Some(Self::V21),
            COMPAT_V20 if backwards_compatibility => Some(Self::V20),
            _ => None,
        }
    }

    /// Returns the player-state channel name for this protocol version.
    #[must_use]
    pub const fn state_channel(self) -> &'static str {
        match self {
            Self::V20 => CH_LEGACY_STATE,
            Self::V21 => CH_STATE,
        }
    }

    /// Returns the bulk player-states channel name for this protocol version.
    #[must_use]
    pub const fn states_channel(self) -> &'static str {
        match self {
            Self::V20 => CH_LEGACY_STATES,
            Self::V21 => CH_STATES,
        }
    }
}

/// Simple Voice Chat group isolation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupType {
    /// Group members hear each other and nearby non-group players.
    #[default]
    Normal = 0,
    /// Group members hear each other and everyone else; nearby players hear them.
    Open = 1,
    /// Group members only hear each other.
    Isolated = 2,
}

impl GroupType {
    /// Converts a wire `i16` value into a [`Self`], defaulting unknown values to [`Self::Normal`].
    #[must_use]
    pub const fn from_wire(value: i16) -> Self {
        match value {
            1 => Self::Open,
            2 => Self::Isolated,
            _ => Self::Normal,
        }
    }

    /// Converts this group type to its wire `i16` representation.
    #[must_use]
    pub const fn to_wire(self) -> i16 {
        self as i16
    }
}

// ---------------------------------------------------------------------------
// Minimal Minecraft `FriendlyByteBuf` reader / writer helpers
// ---------------------------------------------------------------------------

struct BufReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BufReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], &'static str> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or("voice buffer length overflow")?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or("unexpected end of voice packet")?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, &'static str> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_bool(&mut self) -> Result<bool, &'static str> {
        Ok(self.read_u8()? != 0)
    }

    fn read_i16(&mut self) -> Result<i16, &'static str> {
        let bytes: [u8; 2] = self
            .read_bytes(2)?
            .try_into()
            .map_err(|_| "invalid i16 slice")?;
        Ok(i16::from_be_bytes(bytes))
    }

    fn read_i32(&mut self) -> Result<i32, &'static str> {
        let bytes: [u8; 4] = self
            .read_bytes(4)?
            .try_into()
            .map_err(|_| "invalid i32 slice")?;
        Ok(i32::from_be_bytes(bytes))
    }

    fn read_i64(&mut self) -> Result<i64, &'static str> {
        let bytes: [u8; 8] = self
            .read_bytes(8)?
            .try_into()
            .map_err(|_| "invalid i64 slice")?;
        Ok(i64::from_be_bytes(bytes))
    }

    #[cfg(test)]
    fn read_f32(&mut self) -> Result<f32, &'static str> {
        let bytes: [u8; 4] = self
            .read_bytes(4)?
            .try_into()
            .map_err(|_| "invalid f32 slice")?;
        Ok(f32::from_be_bytes(bytes))
    }

    fn read_f64(&mut self) -> Result<f64, &'static str> {
        let bytes: [u8; 8] = self
            .read_bytes(8)?
            .try_into()
            .map_err(|_| "invalid f64 slice")?;
        Ok(f64::from_be_bytes(bytes))
    }

    fn read_uuid(&mut self) -> Result<Uuid, &'static str> {
        let bytes: [u8; 16] = self
            .read_bytes(16)?
            .try_into()
            .map_err(|_| "invalid UUID slice")?;
        Ok(Uuid::from_bytes(bytes))
    }

    fn read_fixed_array<const N: usize>(&mut self) -> Result<[u8; N], &'static str> {
        self.read_bytes(N)?
            .try_into()
            .map_err(|_| "invalid fixed byte array")
    }

    fn read_var_int(&mut self) -> Result<i32, &'static str> {
        let mut value: i32 = 0;
        let mut shift: u32 = 0;
        loop {
            let byte = self.read_u8()?;
            value |= i32::from(byte & 0x7F) << shift;
            if (byte & 0x80) == 0 {
                return Ok(value);
            }
            shift += 7;
            if shift >= 35 {
                return Err("VarInt too big in voice packet");
            }
        }
    }

    fn read_byte_array(&mut self, max_len: usize) -> Result<&'a [u8], &'static str> {
        let len_i32 = self.read_var_int()?;
        if len_i32 < 0 {
            return Err("negative byte array length");
        }
        let len = len_i32 as usize;
        if len > max_len {
            return Err("byte array exceeds maximum length");
        }
        self.read_bytes(len)
    }

    fn read_utf(&mut self, max_chars: usize) -> Result<String, &'static str> {
        let max_bytes = max_chars.saturating_mul(3);
        let bytes = self.read_byte_array(max_bytes)?;
        let s = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 string in voice packet")?;
        if s.encode_utf16().count() > max_chars {
            return Err("string exceeds maximum length");
        }
        Ok(s.to_string())
    }

    fn read_opt_utf(&mut self, max_chars: usize) -> Result<Option<String>, &'static str> {
        if self.read_bool()? {
            Ok(Some(self.read_utf(max_chars)?))
        } else {
            Ok(None)
        }
    }
}

/// Writes a Minecraft `VarInt` to `out`.
pub fn write_var_int(out: &mut Vec<u8>, value: i32) {
    let mut v = value as u32;
    loop {
        if (v & !0x7F) == 0 {
            out.push(v as u8);
            return;
        }
        out.push(((v & 0x7F) | 0x80) as u8);
        v >>= 7;
    }
}

fn write_byte_array(out: &mut Vec<u8>, data: &[u8]) {
    write_var_int(out, data.len() as i32);
    out.extend_from_slice(data);
}

fn write_utf(out: &mut Vec<u8>, s: &str, max_chars: usize) {
    let max_bytes = max_chars.saturating_mul(3);
    if s.len() <= max_bytes && s.encode_utf16().count() <= max_chars {
        write_byte_array(out, s.as_bytes());
        return;
    }
    let mut byte_len = 0usize;
    let mut utf16_len = 0usize;
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let ch_bytes = ch.len_utf8();
        let ch_utf16 = ch.len_utf16();
        if byte_len + ch_bytes > max_bytes || utf16_len + ch_utf16 > max_chars {
            break;
        }
        byte_len += ch_bytes;
        utf16_len += ch_utf16;
        end = idx + ch_bytes;
    }
    write_byte_array(out, &s.as_bytes()[..end]);
}

fn write_opt_utf(out: &mut Vec<u8>, value: Option<&str>, max_chars: usize) {
    match value {
        Some(s) => {
            out.push(1);
            write_utf(out, s, max_chars);
        }
        None => out.push(0),
    }
}

fn write_uuid(out: &mut Vec<u8>, uuid: Uuid) {
    out.extend_from_slice(uuid.as_bytes());
}

fn write_bool(out: &mut Vec<u8>, value: bool) {
    out.push(u8::from(value));
}

// ---------------------------------------------------------------------------
// TCP custom payload packets
// ---------------------------------------------------------------------------

/// `voicechat:request_secret` (client → server).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestSecretPacket {
    /// Requested Simple Voice Chat compatibility version.
    pub compatibility_version: i32,
}

impl RequestSecretPacket {
    /// Decodes a `RequestSecretPacket` from raw custom payload bytes.
    pub fn decode(data: &[u8]) -> Result<Self, &'static str> {
        let mut r = BufReader::new(data);
        Ok(Self {
            compatibility_version: r.read_i32()?,
        })
    }

    /// Encodes this packet into `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.compatibility_version.to_be_bytes());
    }
}

/// `voicechat:secret` (server → client).
#[derive(Debug, Clone, PartialEq)]
pub struct SecretPacket {
    /// Per-connection AES-128-GCM secret.
    pub secret: [u8; SECRET_SIZE],
    /// Random UDP connection identifier (omitted on v20 wire format).
    pub connection_id: Uuid,
    /// UDP port of the voice server.
    pub server_port: i32,
    /// Player UUID.
    pub player_uuid: Uuid,
    /// Opus codec ordinal (`0` = voip, `1` = audio, `2` = `restricted_lowdelay`).
    pub codec: u8,
    /// Maximum transmission unit size.
    pub mtu_size: i32,
    /// Proximity voice chat distance in blocks.
    pub voice_chat_distance: f64,
    /// Keep-alive interval in milliseconds.
    pub keep_alive: i32,
    /// Whether voice groups are enabled.
    pub groups_enabled: bool,
    /// Advertised voice server host string (empty to reuse Minecraft host).
    pub voice_host: String,
    /// Whether recording is allowed.
    pub allow_recording: bool,
}

impl SecretPacket {
    /// Decodes a `SecretPacket` using the specified protocol version layout.
    pub fn decode(ver: ProtocolVersion, data: &[u8]) -> Result<Self, &'static str> {
        let mut r = BufReader::new(data);
        let secret = r.read_fixed_array::<SECRET_SIZE>()?;
        let connection_id = match ver {
            ProtocolVersion::V21 => r.read_uuid()?,
            ProtocolVersion::V20 => Uuid::nil(),
        };
        let server_port = r.read_i32()?;
        let player_uuid = r.read_uuid()?;
        let codec = r.read_u8()?;
        let mtu_size = r.read_i32()?.clamp(MIN_MTU_SIZE, MAX_MTU_SIZE);
        let voice_chat_distance = r.read_f64()?;
        let keep_alive = r.read_i32()?;
        let groups_enabled = r.read_bool()?;
        let voice_host = r.read_utf(MAX_DEFAULT_STRING_LEN)?;
        let allow_recording = r.read_bool()?;
        Ok(Self {
            secret,
            connection_id,
            server_port,
            player_uuid,
            codec,
            mtu_size,
            voice_chat_distance,
            keep_alive,
            groups_enabled,
            voice_host,
            allow_recording,
        })
    }

    /// Encodes this packet into `out` for the given protocol version.
    pub fn encode_into(&self, ver: ProtocolVersion, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.secret);
        if ver == ProtocolVersion::V21 {
            write_uuid(out, self.connection_id);
        }
        out.extend_from_slice(&self.server_port.to_be_bytes());
        write_uuid(out, self.player_uuid);
        out.push(self.codec);
        out.extend_from_slice(&self.mtu_size.to_be_bytes());
        out.extend_from_slice(&self.voice_chat_distance.to_be_bytes());
        out.extend_from_slice(&self.keep_alive.to_be_bytes());
        write_bool(out, self.groups_enabled);
        write_utf(out, &self.voice_host, MAX_DEFAULT_STRING_LEN);
        write_bool(out, self.allow_recording);
    }
}

/// Client mute/disable update (`voicechat:client_state` in v21, `voicechat:update_state` in v20).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientStatePacket {
    /// Client-reported muted flag (`None` on legacy v20 which only sends `disabled`).
    pub muted: Option<bool>,
    /// Client-reported disabled flag.
    pub disabled: bool,
}

impl ClientStatePacket {
    /// Decodes either v21 `client_state` (`muted`, `disabled`) or v20 `update_state` (`disabled`).
    pub fn decode(ver: ProtocolVersion, data: &[u8]) -> Result<Self, &'static str> {
        let mut r = BufReader::new(data);
        match ver {
            ProtocolVersion::V21 => {
                let muted = r.read_bool()?;
                let disabled = r.read_bool()?;
                Ok(Self {
                    muted: Some(muted),
                    disabled,
                })
            }
            ProtocolVersion::V20 => {
                let disabled = r.read_bool()?;
                Ok(Self {
                    muted: None,
                    disabled,
                })
            }
        }
    }

    /// Encodes this packet into `out` for the given protocol version.
    pub fn encode_into(&self, ver: ProtocolVersion, out: &mut Vec<u8>) {
        if ver == ProtocolVersion::V21 {
            write_bool(out, self.muted.unwrap_or(false));
        }
        write_bool(out, self.disabled);
    }
}

/// Wire representation of a player's voice chat state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerVoiceStateWire {
    /// Player muted their microphone.
    pub muted: bool,
    /// Server force-muted this player.
    pub force_muted: bool,
    /// Player disabled voice chat.
    pub disabled: bool,
    /// Server force-disabled voice chat for this player.
    pub force_disabled: bool,
    /// Player is not connected to the voice UDP server.
    pub disconnected: bool,
    /// Player UUID.
    pub uuid: Uuid,
    /// Player display/account name.
    pub name: String,
    /// Current group UUID, if any.
    pub group: Option<Uuid>,
}

const STATE_MUTED_BIT: u8 = 1 << 0;
const STATE_FORCE_MUTED_BIT: u8 = 1 << 1;
const STATE_DISABLED_BIT: u8 = 1 << 2;
const STATE_FORCE_DISABLED_BIT: u8 = 1 << 3;
const STATE_DISCONNECTED_BIT: u8 = 1 << 4;
const STATE_HAS_GROUP_BIT: u8 = 1 << 5;

impl PlayerVoiceStateWire {
    /// Decodes a player state entry using the given protocol version layout.
    pub fn decode(ver: ProtocolVersion, data: &[u8]) -> Result<Self, &'static str> {
        let mut r = BufReader::new(data);
        Self::decode_from(ver, &mut r)
    }

    fn decode_from(ver: ProtocolVersion, r: &mut BufReader<'_>) -> Result<Self, &'static str> {
        match ver {
            ProtocolVersion::V21 => {
                let flags = r.read_u8()?;
                let uuid = r.read_uuid()?;
                let name = r.read_utf(MAX_PLAYER_NAME_LEN)?;
                let group = ((flags & STATE_HAS_GROUP_BIT) != 0)
                    .then(|| r.read_uuid())
                    .transpose()?;
                Ok(Self {
                    muted: (flags & STATE_MUTED_BIT) != 0,
                    force_muted: (flags & STATE_FORCE_MUTED_BIT) != 0,
                    disabled: (flags & STATE_DISABLED_BIT) != 0,
                    force_disabled: (flags & STATE_FORCE_DISABLED_BIT) != 0,
                    disconnected: (flags & STATE_DISCONNECTED_BIT) != 0,
                    uuid,
                    name,
                    group,
                })
            }
            ProtocolVersion::V20 => {
                let disabled = r.read_bool()?;
                let disconnected = r.read_bool()?;
                let uuid = r.read_uuid()?;
                let name = r.read_utf(MAX_DEFAULT_STRING_LEN)?;
                let group = r.read_bool()?.then(|| r.read_uuid()).transpose()?;
                Ok(Self {
                    muted: false,
                    force_muted: false,
                    disabled,
                    force_disabled: false,
                    disconnected,
                    uuid,
                    name,
                    group,
                })
            }
        }
    }

    /// Encodes this player state entry into `out` for the given protocol version.
    pub fn encode_into(&self, ver: ProtocolVersion, out: &mut Vec<u8>) {
        match ver {
            ProtocolVersion::V21 => {
                let mut flags = 0u8;
                if self.muted {
                    flags |= STATE_MUTED_BIT;
                }
                if self.force_muted {
                    flags |= STATE_FORCE_MUTED_BIT;
                }
                if self.disabled {
                    flags |= STATE_DISABLED_BIT;
                }
                if self.force_disabled {
                    flags |= STATE_FORCE_DISABLED_BIT;
                }
                if self.disconnected {
                    flags |= STATE_DISCONNECTED_BIT;
                }
                if self.group.is_some() {
                    flags |= STATE_HAS_GROUP_BIT;
                }
                out.push(flags);
                write_uuid(out, self.uuid);
                write_utf(out, &self.name, MAX_PLAYER_NAME_LEN);
            }
            ProtocolVersion::V20 => {
                write_bool(out, self.disabled || self.force_disabled);
                write_bool(out, self.disconnected);
                write_uuid(out, self.uuid);
                write_utf(out, &self.name, MAX_DEFAULT_STRING_LEN);
                write_bool(out, self.group.is_some());
            }
        }
        if let Some(group_id) = self.group {
            write_uuid(out, group_id);
        }
    }
}

/// Encodes a bulk `voicechat:states` / `voicechat:player_states` packet into `out`.
pub fn encode_player_states_into(
    states: &[PlayerVoiceStateWire],
    ver: ProtocolVersion,
    out: &mut Vec<u8>,
) {
    out.extend_from_slice(&(states.len() as i32).to_be_bytes());
    for state in states {
        state.encode_into(ver, out);
    }
}

/// Decodes a bulk `voicechat:states` / `voicechat:player_states` packet.
pub fn decode_player_states(
    ver: ProtocolVersion,
    data: &[u8],
) -> Result<Vec<PlayerVoiceStateWire>, &'static str> {
    let mut r = BufReader::new(data);
    let count = r.read_i32()?;
    if count < 0 {
        return Err("negative player state count");
    }
    let count = count as usize;
    let mut states = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        states.push(PlayerVoiceStateWire::decode_from(ver, &mut r)?);
    }
    Ok(states)
}

/// Encodes a `voicechat:remove_state` packet into `out`.
pub fn encode_remove_player_state_into(player_uuid: Uuid, out: &mut Vec<u8>) {
    write_uuid(out, player_uuid);
}

/// Wire representation of a voice chat group (`voicechat:add_group`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientGroupWire {
    /// Group UUID.
    pub id: Uuid,
    /// Display name (max 24 UTF-16 code units).
    pub name: String,
    /// Whether joining requires a password.
    pub has_password: bool,
    /// Whether the group persists when empty.
    pub persistent: bool,
    /// Whether the group is hidden from the UI list.
    pub hidden: bool,
    /// Group isolation mode.
    pub group_type: GroupType,
}

impl ClientGroupWire {
    /// Decodes a `ClientGroupWire` from custom payload bytes.
    pub fn decode(data: &[u8]) -> Result<Self, &'static str> {
        let mut r = BufReader::new(data);
        Ok(Self {
            id: r.read_uuid()?,
            name: r.read_utf(MAX_GROUP_NAME_LEN)?,
            has_password: r.read_bool()?,
            persistent: r.read_bool()?,
            hidden: r.read_bool()?,
            group_type: GroupType::from_wire(r.read_i16()?),
        })
    }

    /// Encodes this group into `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        write_uuid(out, self.id);
        write_utf(out, &self.name, MAX_GROUP_NAME_LEN);
        write_bool(out, self.has_password);
        write_bool(out, self.persistent);
        write_bool(out, self.hidden);
        out.extend_from_slice(&self.group_type.to_wire().to_be_bytes());
    }
}

/// Encodes a `voicechat:remove_group` packet into `out`.
pub fn encode_remove_group_into(group_id: Uuid, out: &mut Vec<u8>) {
    write_uuid(out, group_id);
}

/// `voicechat:create_group` (client → server).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateGroupPacket {
    /// Requested group name (max 24 UTF-16 code units).
    pub name: String,
    /// Optional password (max 256 UTF-16 code units).
    pub password: Option<String>,
    /// Requested group isolation mode.
    pub group_type: GroupType,
}

impl CreateGroupPacket {
    /// Decodes a `CreateGroupPacket` from custom payload bytes.
    pub fn decode(data: &[u8]) -> Result<Self, &'static str> {
        let mut r = BufReader::new(data);
        let name = r.read_utf(MAX_GROUP_NAME_LEN)?;
        let password = r.read_opt_utf(MAX_GROUP_PASSWORD_LEN)?;
        let group_type = GroupType::from_wire(r.read_i16()?);
        Ok(Self {
            name,
            password,
            group_type,
        })
    }

    /// Encodes this packet into `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        write_utf(out, &self.name, MAX_GROUP_NAME_LEN);
        write_opt_utf(out, self.password.as_deref(), MAX_GROUP_PASSWORD_LEN);
        out.extend_from_slice(&self.group_type.to_wire().to_be_bytes());
    }
}

/// `voicechat:set_group` (client → server).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinGroupPacket {
    /// Target group UUID.
    pub group_id: Uuid,
    /// Optional password (max 256 UTF-16 code units).
    pub password: Option<String>,
}

impl JoinGroupPacket {
    /// Decodes a `JoinGroupPacket` from custom payload bytes.
    pub fn decode(data: &[u8]) -> Result<Self, &'static str> {
        let mut r = BufReader::new(data);
        let group_id = r.read_uuid()?;
        let password = r.read_opt_utf(MAX_GROUP_PASSWORD_LEN)?;
        Ok(Self { group_id, password })
    }

    /// Encodes this packet into `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        write_uuid(out, self.group_id);
        write_opt_utf(out, self.password.as_deref(), MAX_GROUP_PASSWORD_LEN);
    }
}

/// `voicechat:joined_group` (server → client).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinedGroupPacket {
    /// Joined group UUID, or `None` when not in a group / rejected.
    pub group_id: Option<Uuid>,
    /// Whether the join attempt failed due to an incorrect password.
    pub wrong_password: bool,
}

impl JoinedGroupPacket {
    /// Decodes a `JoinedGroupPacket` from custom payload bytes.
    pub fn decode(data: &[u8]) -> Result<Self, &'static str> {
        let mut r = BufReader::new(data);
        let group_id = r.read_bool()?.then(|| r.read_uuid()).transpose()?;
        let wrong_password = r.read_bool()?;
        Ok(Self {
            group_id,
            wrong_password,
        })
    }

    /// Encodes this packet into `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        write_bool(out, self.group_id.is_some());
        if let Some(group_id) = self.group_id {
            write_uuid(out, group_id);
        }
        write_bool(out, self.wrong_password);
    }
}

/// Wire representation of a volume category (`voicechat:add_category`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeCategoryWire {
    /// Category ID (max 16 chars, `[a-z_]`).
    pub id: String,
    /// Fallback display name (max 16 chars).
    pub name: String,
    /// Optional translation key for the name (max 256 chars).
    pub name_translation_key: Option<String>,
    /// Optional fallback description (max 256 chars).
    pub description: Option<String>,
    /// Optional translation key for the description (max 256 chars).
    pub description_translation_key: Option<String>,
    /// Optional 16×16 ARGB icon stored in column-major order (256 `i32`s).
    pub icon: Option<Vec<i32>>,
    /// Optional parent category ID (v21 only; omitted on v20 wire format).
    pub parent: Option<String>,
}

impl VolumeCategoryWire {
    /// Decodes a `VolumeCategoryWire` using the given protocol version layout.
    pub fn decode(ver: ProtocolVersion, data: &[u8]) -> Result<Self, &'static str> {
        let mut r = BufReader::new(data);
        let id = r.read_utf(MAX_CATEGORY_ID_LEN)?;
        let name = r.read_utf(MAX_CATEGORY_ID_LEN)?;
        let str_limit = match ver {
            ProtocolVersion::V21 => MAX_PLAYER_NAME_LEN,
            ProtocolVersion::V20 => MAX_DEFAULT_STRING_LEN,
        };
        let name_translation_key = r.read_opt_utf(str_limit)?;
        let description = r.read_opt_utf(str_limit)?;
        let description_translation_key = r.read_opt_utf(str_limit)?;
        let icon = r
            .read_bool()?
            .then(|| {
                let mut pixels = Vec::with_capacity(CATEGORY_ICON_PIXELS);
                for _ in 0..CATEGORY_ICON_PIXELS {
                    pixels.push(r.read_i32()?);
                }
                Ok::<Vec<i32>, &'static str>(pixels)
            })
            .transpose()?;
        let parent = match ver {
            ProtocolVersion::V21 => r.read_opt_utf(MAX_CATEGORY_ID_LEN)?,
            ProtocolVersion::V20 => None,
        };
        Ok(Self {
            id,
            name,
            name_translation_key,
            description,
            description_translation_key,
            icon,
            parent,
        })
    }

    /// Encodes this volume category into `out` for the given protocol version.
    pub fn encode_into(&self, ver: ProtocolVersion, out: &mut Vec<u8>) {
        write_utf(out, &self.id, MAX_CATEGORY_ID_LEN);
        write_utf(out, &self.name, MAX_CATEGORY_ID_LEN);
        let str_limit = match ver {
            ProtocolVersion::V21 => MAX_PLAYER_NAME_LEN,
            ProtocolVersion::V20 => MAX_DEFAULT_STRING_LEN,
        };
        write_opt_utf(out, self.name_translation_key.as_deref(), str_limit);
        write_opt_utf(out, self.description.as_deref(), str_limit);
        write_opt_utf(out, self.description_translation_key.as_deref(), str_limit);
        match self.icon.as_deref() {
            Some(pixels) if pixels.len() == CATEGORY_ICON_PIXELS => {
                out.push(1);
                for &pixel in pixels {
                    out.extend_from_slice(&pixel.to_be_bytes());
                }
            }
            _ => out.push(0),
        }
        if ver == ProtocolVersion::V21 {
            write_opt_utf(out, self.parent.as_deref(), MAX_CATEGORY_ID_LEN);
        }
    }
}

/// Encodes a `voicechat:remove_category` packet into `out`.
pub fn encode_remove_category_into(category_id: &str, out: &mut Vec<u8>) {
    write_utf(out, category_id, MAX_CATEGORY_ID_LEN);
}

// ---------------------------------------------------------------------------
// UDP framing & packet codecs
// ---------------------------------------------------------------------------

/// Parses the outer framing of a client → server UDP datagram.
///
/// Validates [`UDP_MAGIC_BYTE`], reads the 16-byte identifier (`connection_id`
/// for v21 or `player_uuid` for v20), and returns the encrypted payload slice.
pub fn parse_outer_client_datagram(buf: &[u8]) -> Result<(Uuid, &[u8]), &'static str> {
    let mut r = BufReader::new(buf);
    if r.read_u8()? != UDP_MAGIC_BYTE {
        return Err("invalid voice UDP magic byte");
    }
    let id = r.read_uuid()?;
    let encrypted = r.read_byte_array(MAX_UDP_ENCRYPTED_LEN)?;
    Ok((id, encrypted))
}

/// Encodes the outer framing of a server → client UDP datagram into `out`.
pub fn encode_outer_server_datagram(encrypted: &[u8], out: &mut Vec<u8>) {
    out.push(UDP_MAGIC_BYTE);
    write_byte_array(out, encrypted);
}

/// Parses an unencrypted `PING_V1` probe payload (`UUID` + `i64` timestamp).
pub fn parse_ping_v1_request(payload: &[u8]) -> Result<(Uuid, i64), &'static str> {
    if payload.len() > PING_V1_PAYLOAD_SIZE {
        return Err("PING_V1 payload too large");
    }
    let mut r = BufReader::new(payload);
    let id = r.read_uuid()?;
    let timestamp = r.read_i64()?;
    Ok((id, timestamp))
}

/// Encodes an unencrypted `PING_V1` response (`UUID` + `i64` timestamp) into `out`.
pub fn encode_ping_v1_response(id: Uuid, timestamp: i64, out: &mut Vec<u8>) {
    write_uuid(out, id);
    out.extend_from_slice(&timestamp.to_be_bytes());
}

/// Decoded client → server plaintext UDP packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UdpClientPacket {
    /// Microphone Opus frame (`0x01`).
    Mic {
        /// Encoded Opus audio bytes.
        data: Vec<u8>,
        /// Monotonic frame sequence number.
        sequence_number: i64,
        /// Whether the speaker is whispering.
        whispering: bool,
    },
    /// v21 authentication packet (`0x05`, empty payload).
    AuthenticateV21,
    /// Legacy v20 authentication packet (`0x05`, player UUID + secret).
    AuthenticateV20 {
        /// Client player UUID.
        player_uuid: Uuid,
        /// Client AES-128 secret.
        secret: [u8; SECRET_SIZE],
    },
    /// Latency/debug ping packet (`0x07`).
    Ping {
        /// Ping identifier UUID.
        id: Uuid,
        /// Client timestamp.
        timestamp: i64,
    },
    /// Keep-alive packet (`0x08`).
    KeepAlive,
    /// v21 connection verification packet (`0x09`, 16-byte HMAC nonce).
    ConnectionCheckV21 {
        /// Echoed handshake nonce from `AuthenticateAckPacket`.
        nonce: [u8; NONCE_SIZE],
    },
    /// Legacy v20 connection verification packet (`0x09`, empty payload).
    ConnectionCheckV20,
}

/// Decodes a decrypted client → server UDP packet according to `ver`.
pub fn decode_client_udp_packet(
    ver: ProtocolVersion,
    plaintext: &[u8],
) -> Result<UdpClientPacket, &'static str> {
    let mut r = BufReader::new(plaintext);
    let packet_id = r.read_u8()?;
    match packet_id {
        UDP_PKT_MIC => {
            let data = r.read_byte_array(MAX_OPUS_PAYLOAD_LEN)?.to_vec();
            let sequence_number = r.read_i64()?;
            let whispering = r.read_bool()?;
            Ok(UdpClientPacket::Mic {
                data,
                sequence_number,
                whispering,
            })
        }
        UDP_PKT_AUTHENTICATE => match ver {
            ProtocolVersion::V21 => Ok(UdpClientPacket::AuthenticateV21),
            ProtocolVersion::V20 => {
                let player_uuid = r.read_uuid()?;
                let secret = r.read_fixed_array::<SECRET_SIZE>()?;
                Ok(UdpClientPacket::AuthenticateV20 {
                    player_uuid,
                    secret,
                })
            }
        },
        UDP_PKT_PING => {
            let id = r.read_uuid()?;
            let timestamp = r.read_i64()?;
            Ok(UdpClientPacket::Ping { id, timestamp })
        }
        UDP_PKT_KEEP_ALIVE => Ok(UdpClientPacket::KeepAlive),
        UDP_PKT_CONNECTION_CHECK => match ver {
            ProtocolVersion::V21 => {
                let nonce = r.read_fixed_array::<NONCE_SIZE>()?;
                Ok(UdpClientPacket::ConnectionCheckV21 { nonce })
            }
            ProtocolVersion::V20 => Ok(UdpClientPacket::ConnectionCheckV20),
        },
        _ => Err("unknown client voice UDP packet ID"),
    }
}

/// Encodes a plaintext `PlayerSoundPacket` (`0x02`) into `out`.
#[expect(clippy::too_many_arguments)]
pub fn encode_player_sound_into(
    channel_id: Uuid,
    sender: Uuid,
    opus_data: &[u8],
    seq: i64,
    distance: f32,
    whispering: bool,
    category: Option<&str>,
    out: &mut Vec<u8>,
) {
    out.push(UDP_PKT_PLAYER_SOUND);
    write_uuid(out, channel_id);
    write_uuid(out, sender);
    write_byte_array(out, opus_data);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&distance.to_be_bytes());
    let mut flags = 0u8;
    if whispering {
        flags |= SOUND_FLAG_WHISPER;
    }
    if category.is_some() {
        flags |= SOUND_FLAG_HAS_CATEGORY;
    }
    out.push(flags);
    if let Some(cat) = category {
        write_utf(out, cat, MAX_CATEGORY_ID_LEN);
    }
}

/// Encodes a plaintext `GroupSoundPacket` (`0x03`) into `out`.
pub fn encode_group_sound_into(
    channel_id: Uuid,
    sender: Uuid,
    opus_data: &[u8],
    seq: i64,
    category: Option<&str>,
    out: &mut Vec<u8>,
) {
    out.push(UDP_PKT_GROUP_SOUND);
    write_uuid(out, channel_id);
    write_uuid(out, sender);
    write_byte_array(out, opus_data);
    out.extend_from_slice(&seq.to_be_bytes());
    let flags = if category.is_some() {
        SOUND_FLAG_HAS_CATEGORY
    } else {
        0
    };
    out.push(flags);
    if let Some(cat) = category {
        write_utf(out, cat, MAX_CATEGORY_ID_LEN);
    }
}

/// Encodes a plaintext `LocationSoundPacket` (`0x04`) into `out`.
#[expect(clippy::too_many_arguments)]
pub fn encode_location_sound_into(
    channel_id: Uuid,
    sender: Uuid,
    pos: [f64; 3],
    opus_data: &[u8],
    seq: i64,
    distance: f32,
    category: Option<&str>,
    out: &mut Vec<u8>,
) {
    out.push(UDP_PKT_LOCATION_SOUND);
    write_uuid(out, channel_id);
    write_uuid(out, sender);
    out.extend_from_slice(&pos[0].to_be_bytes());
    out.extend_from_slice(&pos[1].to_be_bytes());
    out.extend_from_slice(&pos[2].to_be_bytes());
    write_byte_array(out, opus_data);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&distance.to_be_bytes());
    let flags = if category.is_some() {
        SOUND_FLAG_HAS_CATEGORY
    } else {
        0
    };
    out.push(flags);
    if let Some(cat) = category {
        write_utf(out, cat, MAX_CATEGORY_ID_LEN);
    }
}

/// Encodes a plaintext `AuthenticateAckPacket` (`0x06`) into `out`.
///
/// v21 appends the 16-byte handshake nonce; v20 emits an empty payload.
pub fn encode_authenticate_ack_into(
    ver: ProtocolVersion,
    nonce: [u8; NONCE_SIZE],
    out: &mut Vec<u8>,
) {
    out.push(UDP_PKT_AUTHENTICATE_ACK);
    if ver == ProtocolVersion::V21 {
        out.extend_from_slice(&nonce);
    }
}

/// Encodes a plaintext `PingPacket` (`0x07`) into `out`.
pub fn encode_ping_into(id: Uuid, timestamp: i64, out: &mut Vec<u8>) {
    out.push(UDP_PKT_PING);
    write_uuid(out, id);
    out.extend_from_slice(&timestamp.to_be_bytes());
}

/// Encodes a plaintext `KeepAlivePacket` (`0x08`) into `out`.
pub fn encode_keep_alive_into(out: &mut Vec<u8>) {
    out.push(UDP_PKT_KEEP_ALIVE);
}

/// Encodes a plaintext `ConnectionCheckAckPacket` (`0x0A`) into `out`.
pub fn encode_connection_check_ack_into(out: &mut Vec<u8>) {
    out.push(UDP_PKT_CONNECTION_CHECK_ACK);
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::{
        BufReader, CATEGORY_ICON_PIXELS, ClientGroupWire, ClientStatePacket, CreateGroupPacket,
        GroupType, JoinGroupPacket, JoinedGroupPacket, MAX_CATEGORY_ID_LEN, PING_V1_UUID,
        PlayerVoiceStateWire, ProtocolVersion, RequestSecretPacket, SOUND_FLAG_HAS_CATEGORY,
        SOUND_FLAG_WHISPER, SecretPacket, UDP_MAGIC_BYTE, UDP_PKT_AUTHENTICATE,
        UDP_PKT_AUTHENTICATE_ACK, UDP_PKT_CONNECTION_CHECK, UDP_PKT_CONNECTION_CHECK_ACK,
        UDP_PKT_GROUP_SOUND, UDP_PKT_KEEP_ALIVE, UDP_PKT_LOCATION_SOUND, UDP_PKT_MIC, UDP_PKT_PING,
        UDP_PKT_PLAYER_SOUND, UdpClientPacket, VolumeCategoryWire, decode_client_udp_packet,
        decode_player_states, encode_authenticate_ack_into, encode_connection_check_ack_into,
        encode_group_sound_into, encode_keep_alive_into, encode_location_sound_into,
        encode_outer_server_datagram, encode_ping_into, encode_ping_v1_response,
        encode_player_sound_into, encode_player_states_into, parse_outer_client_datagram,
        parse_ping_v1_request, write_byte_array, write_var_int,
    };

    #[test]
    fn ping_v1_uuid_matches_spec() {
        assert_eq!(
            PING_V1_UUID.to_string(),
            "58bc9ae9-c7a8-45e4-a11c-efbb67199425"
        );
    }

    #[test]
    fn secret_packet_v21_vs_v20() {
        let pkt = SecretPacket {
            secret: [0x11; 16],
            connection_id: Uuid::from_u128(0xAA),
            server_port: 24454,
            player_uuid: Uuid::from_u128(0xBB),
            codec: 2,
            mtu_size: 1275,
            voice_chat_distance: 48.0,
            keep_alive: 1000,
            groups_enabled: true,
            voice_host: "voice.beetroot.gg".to_string(),
            allow_recording: false,
        };

        let mut v21 = Vec::new();
        pkt.encode_into(ProtocolVersion::V21, &mut v21);
        let decoded_v21 = SecretPacket::decode(ProtocolVersion::V21, &v21).unwrap();
        assert_eq!(decoded_v21, pkt);

        let mut v20 = Vec::new();
        pkt.encode_into(ProtocolVersion::V20, &mut v20);
        // v20 omits the 16-byte connection_id.
        assert_eq!(v21.len() - v20.len(), 16);
        let decoded_v20 = SecretPacket::decode(ProtocolVersion::V20, &v20).unwrap();
        assert_eq!(decoded_v20.connection_id, Uuid::nil());
        assert_eq!(decoded_v20.secret, pkt.secret);
        assert_eq!(decoded_v20.server_port, pkt.server_port);
        assert_eq!(decoded_v20.player_uuid, pkt.player_uuid);
        assert_eq!(decoded_v20.voice_host, pkt.voice_host);
        assert_eq!(decoded_v20.allow_recording, pkt.allow_recording);
    }

    #[test]
    fn request_secret_and_client_state_v21_v20() {
        let req = RequestSecretPacket {
            compatibility_version: 21,
        };
        let mut buf = Vec::new();
        req.encode_into(&mut buf);
        assert_eq!(RequestSecretPacket::decode(&buf).unwrap(), req);

        let v21_state = ClientStatePacket::decode(ProtocolVersion::V21, &[1, 0]).unwrap();
        assert_eq!(
            v21_state,
            ClientStatePacket {
                muted: Some(true),
                disabled: false
            }
        );

        let v20_state = ClientStatePacket::decode(ProtocolVersion::V20, &[1]).unwrap();
        assert_eq!(
            v20_state,
            ClientStatePacket {
                muted: None,
                disabled: true
            }
        );
    }

    #[test]
    fn player_state_v21_bitfield_and_v20_booleans() {
        let state = PlayerVoiceStateWire {
            muted: true,
            force_muted: false,
            disabled: false,
            force_disabled: true,
            disconnected: true,
            uuid: Uuid::from_u128(0x1234),
            name: "Steve".to_string(),
            group: Some(Uuid::from_u128(0x5678)),
        };

        let mut v21 = Vec::new();
        state.encode_into(ProtocolVersion::V21, &mut v21);
        // bit 0 (muted) | bit 3 (force_disabled) | bit 4 (disconnected) | bit 5 (has_group)
        assert_eq!(v21[0], 0b0011_1001);
        assert_eq!(
            PlayerVoiceStateWire::decode(ProtocolVersion::V21, &v21).unwrap(),
            state
        );

        let mut v20 = Vec::new();
        state.encode_into(ProtocolVersion::V20, &mut v20);
        // v20 writes disabled || force_disabled, then disconnected
        assert_eq!(&v20[..2], &[1, 1]);
        let decoded_v20 = PlayerVoiceStateWire::decode(ProtocolVersion::V20, &v20).unwrap();
        assert!(decoded_v20.disabled);
        assert!(decoded_v20.disconnected);
        assert_eq!(decoded_v20.uuid, state.uuid);
        assert_eq!(decoded_v20.name, state.name);
        assert_eq!(decoded_v20.group, state.group);

        let mut bulk = Vec::new();
        encode_player_states_into(std::slice::from_ref(&state), ProtocolVersion::V21, &mut bulk);
        assert_eq!(
            decode_player_states(ProtocolVersion::V21, &bulk).unwrap(),
            vec![state]
        );
    }

    #[test]
    fn group_and_category_packets_round_trip() {
        let group = ClientGroupWire {
            id: Uuid::from_u128(7),
            name: "Squad".to_string(),
            has_password: true,
            persistent: false,
            hidden: true,
            group_type: GroupType::Isolated,
        };
        let mut buf = Vec::new();
        group.encode_into(&mut buf);
        assert_eq!(ClientGroupWire::decode(&buf).unwrap(), group);

        buf.clear();
        let create = CreateGroupPacket {
            name: "Open".to_string(),
            password: Some("secret".to_string()),
            group_type: GroupType::Open,
        };
        create.encode_into(&mut buf);
        assert_eq!(CreateGroupPacket::decode(&buf).unwrap(), create);

        buf.clear();
        let join = JoinGroupPacket {
            group_id: Uuid::from_u128(9),
            password: None,
        };
        join.encode_into(&mut buf);
        assert_eq!(JoinGroupPacket::decode(&buf).unwrap(), join);

        buf.clear();
        let joined = JoinedGroupPacket {
            group_id: Some(Uuid::from_u128(9)),
            wrong_password: false,
        };
        joined.encode_into(&mut buf);
        assert_eq!(JoinedGroupPacket::decode(&buf).unwrap(), joined);

        let cat = VolumeCategoryWire {
            id: "music".to_string(),
            name: "Music".to_string(),
            name_translation_key: Some("cat.music".to_string()),
            description: None,
            description_translation_key: None,
            icon: Some((0..CATEGORY_ICON_PIXELS as i32).collect()),
            parent: Some("ambient".to_string()),
        };

        let mut v21 = Vec::new();
        cat.encode_into(ProtocolVersion::V21, &mut v21);
        assert_eq!(
            VolumeCategoryWire::decode(ProtocolVersion::V21, &v21).unwrap(),
            cat
        );

        let mut v20 = Vec::new();
        cat.encode_into(ProtocolVersion::V20, &mut v20);
        assert!(v20.len() < v21.len());
        let decoded_v20 = VolumeCategoryWire::decode(ProtocolVersion::V20, &v20).unwrap();
        assert_eq!(decoded_v20.parent, None);
        assert_eq!(decoded_v20.id, cat.id);
        assert_eq!(decoded_v20.icon, cat.icon);
    }

    #[test]
    fn udp_outer_framing_and_ping_v1() {
        let id = Uuid::from_u128(0xDEAD_BEEF);
        let mut client_dg = Vec::new();
        client_dg.push(UDP_MAGIC_BYTE);
        client_dg.extend_from_slice(id.as_bytes());
        write_byte_array(&mut client_dg, b"ciphertext");
        let (parsed_id, payload) = parse_outer_client_datagram(&client_dg).unwrap();
        assert_eq!(parsed_id, id);
        assert_eq!(payload, b"ciphertext");

        let mut server_dg = Vec::new();
        encode_outer_server_datagram(b"reply", &mut server_dg);
        assert_eq!(server_dg[0], UDP_MAGIC_BYTE);
        assert_eq!(server_dg[1], 5);
        assert_eq!(&server_dg[2..], b"reply");

        let mut ping_buf = Vec::new();
        encode_ping_v1_response(id, 123_456_789, &mut ping_buf);
        let (pid, ts) = parse_ping_v1_request(&ping_buf).unwrap();
        assert_eq!(pid, id);
        assert_eq!(ts, 123_456_789);
    }

    #[test]
    fn udp_client_decode_v21_and_v20() {
        // Mic
        let mut mic = vec![UDP_PKT_MIC];
        write_byte_array(&mut mic, &[1, 2, 3]);
        mic.extend_from_slice(&42i64.to_be_bytes());
        mic.push(1);
        assert_eq!(
            decode_client_udp_packet(ProtocolVersion::V21, &mic).unwrap(),
            UdpClientPacket::Mic {
                data: vec![1, 2, 3],
                sequence_number: 42,
                whispering: true,
            }
        );

        // Authenticate v21 vs v20
        assert_eq!(
            decode_client_udp_packet(ProtocolVersion::V21, &[UDP_PKT_AUTHENTICATE]).unwrap(),
            UdpClientPacket::AuthenticateV21
        );
        let mut auth20 = vec![UDP_PKT_AUTHENTICATE];
        let p_uuid = Uuid::from_u128(0xCAFE);
        auth20.extend_from_slice(p_uuid.as_bytes());
        auth20.extend_from_slice(&[0x55; 16]);
        assert_eq!(
            decode_client_udp_packet(ProtocolVersion::V20, &auth20).unwrap(),
            UdpClientPacket::AuthenticateV20 {
                player_uuid: p_uuid,
                secret: [0x55; 16],
            }
        );

        // ConnectionCheck v21 vs v20
        let mut cc21 = vec![UDP_PKT_CONNECTION_CHECK];
        cc21.extend_from_slice(&[0x99; 16]);
        assert_eq!(
            decode_client_udp_packet(ProtocolVersion::V21, &cc21).unwrap(),
            UdpClientPacket::ConnectionCheckV21 { nonce: [0x99; 16] }
        );
        assert_eq!(
            decode_client_udp_packet(ProtocolVersion::V20, &[UDP_PKT_CONNECTION_CHECK]).unwrap(),
            UdpClientPacket::ConnectionCheckV20
        );

        // KeepAlive & Ping
        assert_eq!(
            decode_client_udp_packet(ProtocolVersion::V21, &[UDP_PKT_KEEP_ALIVE]).unwrap(),
            UdpClientPacket::KeepAlive
        );
        let mut ping = vec![UDP_PKT_PING];
        ping.extend_from_slice(p_uuid.as_bytes());
        ping.extend_from_slice(&999i64.to_be_bytes());
        assert_eq!(
            decode_client_udp_packet(ProtocolVersion::V21, &ping).unwrap(),
            UdpClientPacket::Ping {
                id: p_uuid,
                timestamp: 999
            }
        );
    }

    #[test]
    fn udp_server_encoders_exact_layout() {
        let ch = Uuid::from_u128(1);
        let sender = Uuid::from_u128(2);

        let mut p = Vec::new();
        encode_player_sound_into(ch, sender, &[9, 8], 7, 48.0, true, Some("npc"), &mut p);
        let mut r = BufReader::new(&p);
        assert_eq!(r.read_u8().unwrap(), UDP_PKT_PLAYER_SOUND);
        assert_eq!(r.read_uuid().unwrap(), ch);
        assert_eq!(r.read_uuid().unwrap(), sender);
        assert_eq!(r.read_byte_array(1275).unwrap(), &[9, 8]);
        assert_eq!(r.read_i64().unwrap(), 7);
        assert_eq!(r.read_f32().unwrap(), 48.0);
        assert_eq!(
            r.read_u8().unwrap(),
            SOUND_FLAG_WHISPER | SOUND_FLAG_HAS_CATEGORY
        );
        assert_eq!(r.read_utf(MAX_CATEGORY_ID_LEN).unwrap(), "npc");
        assert_eq!(r.pos, p.len());

        let mut g = Vec::new();
        encode_group_sound_into(ch, sender, &[4], 11, None, &mut g);
        let mut rg = BufReader::new(&g);
        assert_eq!(rg.read_u8().unwrap(), UDP_PKT_GROUP_SOUND);
        assert_eq!(rg.read_uuid().unwrap(), ch);
        assert_eq!(rg.read_uuid().unwrap(), sender);
        assert_eq!(rg.read_byte_array(1275).unwrap(), &[4]);
        assert_eq!(rg.read_i64().unwrap(), 11);
        assert_eq!(rg.read_u8().unwrap(), 0);
        assert_eq!(rg.pos, g.len());

        let mut l = Vec::new();
        encode_location_sound_into(
            ch,
            sender,
            [1.0, 64.0, -2.5],
            &[3, 2, 1],
            5,
            24.0,
            Some("music"),
            &mut l,
        );
        let mut rl = BufReader::new(&l);
        assert_eq!(rl.read_u8().unwrap(), UDP_PKT_LOCATION_SOUND);
        assert_eq!(rl.read_uuid().unwrap(), ch);
        assert_eq!(rl.read_uuid().unwrap(), sender);
        assert_eq!(rl.read_f64().unwrap(), 1.0);
        assert_eq!(rl.read_f64().unwrap(), 64.0);
        assert_eq!(rl.read_f64().unwrap(), -2.5);
        assert_eq!(rl.read_byte_array(1275).unwrap(), &[3, 2, 1]);
        assert_eq!(rl.read_i64().unwrap(), 5);
        assert_eq!(rl.read_f32().unwrap(), 24.0);
        assert_eq!(rl.read_u8().unwrap(), SOUND_FLAG_HAS_CATEGORY);
        assert_eq!(rl.read_utf(MAX_CATEGORY_ID_LEN).unwrap(), "music");
        assert_eq!(rl.pos, l.len());

        let mut ack21 = Vec::new();
        encode_authenticate_ack_into(ProtocolVersion::V21, [0xAB; 16], &mut ack21);
        assert_eq!(ack21.len(), 17);
        assert_eq!(ack21[0], UDP_PKT_AUTHENTICATE_ACK);
        assert_eq!(&ack21[1..], &[0xAB; 16]);

        let mut ack20 = Vec::new();
        encode_authenticate_ack_into(ProtocolVersion::V20, [0xAB; 16], &mut ack20);
        assert_eq!(ack20, vec![UDP_PKT_AUTHENTICATE_ACK]);

        let mut ka = Vec::new();
        encode_keep_alive_into(&mut ka);
        assert_eq!(ka, vec![UDP_PKT_KEEP_ALIVE]);

        let mut cc_ack = Vec::new();
        encode_connection_check_ack_into(&mut cc_ack);
        assert_eq!(cc_ack, vec![UDP_PKT_CONNECTION_CHECK_ACK]);

        let mut ping = Vec::new();
        encode_ping_into(sender, 77, &mut ping);
        assert_eq!(ping[0], UDP_PKT_PING);
        assert_eq!(ping.len(), 1 + 16 + 8);

        let mut vi = Vec::new();
        write_var_int(&mut vi, 300);
        let mut rvi = BufReader::new(&vi);
        assert_eq!(rvi.read_var_int().unwrap(), 300);
    }
}
