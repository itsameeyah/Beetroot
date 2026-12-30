use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use dashmap::DashSet;
use pumpkin_util::text::TextComponent;
use pumpkin_util::text::color::NamedColor;
use rustc_hash::FxBuildHasher;
use uuid::Uuid;

use crate::entity::player::Player;
use crate::server::Server;
use crate::world::bossbar::{Bossbar, BossbarColor, BossbarDivisions, BossbarFlags};

static NET_TX_BYTES: AtomicU64 = AtomicU64::new(0);
static NET_RX_BYTES: AtomicU64 = AtomicU64::new(0);

const TPSBAR_UUID: Uuid = Uuid::from_u128(0xbeee_7007_0000_4000_8000_0000_0079_5ba1);

/// Records outbound wire bytes sent over TCP or UDP.
#[inline]
pub fn record_tx_bytes(bytes: usize) {
    NET_TX_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
}

/// Records inbound wire bytes received over TCP or UDP.
#[inline]
pub fn record_rx_bytes(bytes: usize) {
    NET_RX_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Tracks live outbound and inbound network byte rates sampled once per second.
pub struct BandwidthTracker {
    last_tx: AtomicU64,
    last_rx: AtomicU64,
    last_sample_ms: AtomicU64,
    tx_bytes_per_sec: AtomicU64,
    rx_bytes_per_sec: AtomicU64,
}

impl Default for BandwidthTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl BandwidthTracker {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_tx: AtomicU64::new(0),
            last_rx: AtomicU64::new(0),
            last_sample_ms: AtomicU64::new(0),
            tx_bytes_per_sec: AtomicU64::new(0),
            rx_bytes_per_sec: AtomicU64::new(0),
        }
    }

    /// Returns milliseconds elapsed since the last bandwidth sample (or `u64::MAX` before the
    /// first sample).
    #[must_use]
    pub fn elapsed_since_sample_ms(&self) -> u64 {
        let prev_ms = self.last_sample_ms.load(Ordering::Relaxed);
        if prev_ms == 0 {
            return u64::MAX;
        }
        current_time_ms().saturating_sub(prev_ms)
    }

    /// Computes delta bytes over elapsed milliseconds and updates cached rates.
    pub fn sample(&self) {
        let now_ms = current_time_ms();
        let tx = NET_TX_BYTES.load(Ordering::Relaxed);
        let rx = NET_RX_BYTES.load(Ordering::Relaxed);
        let prev_ms = self.last_sample_ms.swap(now_ms, Ordering::Relaxed);
        let prev_tx = self.last_tx.swap(tx, Ordering::Relaxed);
        let prev_rx = self.last_rx.swap(rx, Ordering::Relaxed);
        if prev_ms == 0 {
            return;
        }
        let elapsed_ms = now_ms.saturating_sub(prev_ms);
        if elapsed_ms == 0 {
            return;
        }
        let tx_bps = tx.saturating_sub(prev_tx).saturating_mul(1000) / elapsed_ms;
        let rx_bps = rx.saturating_sub(prev_rx).saturating_mul(1000) / elapsed_ms;
        self.tx_bytes_per_sec.store(tx_bps, Ordering::Relaxed);
        self.rx_bytes_per_sec.store(rx_bps, Ordering::Relaxed);
    }

    /// Returns `(tx_bytes_per_sec, rx_bytes_per_sec)` from the latest sample.
    #[must_use]
    pub fn rates(&self) -> (f64, f64) {
        (
            self.tx_bytes_per_sec.load(Ordering::Relaxed) as f64,
            self.rx_bytes_per_sec.load(Ordering::Relaxed) as f64,
        )
    }
}

/// Returns the current process resident set size (RSS) in bytes, or `0` if unavailable.
#[must_use]
pub fn process_rss_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let Ok(contents) = std::fs::read_to_string("/proc/self/status") else {
            return 0;
        };
        contents
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|kb_str| kb_str.parse::<u64>().ok())
            .map_or(0, |kb| kb.saturating_mul(1024))
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Formats a byte count as human-readable RAM (`GB` at >= 1024 MiB, otherwise `MB`).
#[must_use]
pub fn format_ram(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.2}GB", bytes as f64 / 1_073_741_824.0)
    } else {
        format!("{:.0}MB", bytes as f64 / 1_048_576.0)
    }
}

/// Formats a byte-per-second rate as `MB/s`, `KB/s`, or `B/s`.
#[must_use]
pub fn format_rate(bytes_per_sec: f64) -> String {
    if bytes_per_sec >= 1_000_000.0 {
        format!("{:.1}MB/s", bytes_per_sec / 1_000_000.0)
    } else if bytes_per_sec >= 1_000.0 {
        format!("{:.1}KB/s", bytes_per_sec / 1_000.0)
    } else {
        format!("{bytes_per_sec:.0}B/s")
    }
}

/// Formats a byte-per-second rate as megabits per second (`Mbps`).
#[must_use]
pub fn format_mbps(bytes_per_sec: f64) -> String {
    format!("{:.0}Mbps", bytes_per_sec * 8.0 / 1_000_000.0)
}

/// Returns the bossbar color corresponding to a tick time in milliseconds.
const fn bar_color_for_mspt(mspt: f64) -> BossbarColor {
    if mspt < 30.0 {
        BossbarColor::Green
    } else if mspt < 45.0 {
        BossbarColor::Yellow
    } else {
        BossbarColor::Red
    }
}

/// Returns the text color corresponding to a tick time in milliseconds.
#[must_use]
pub const fn text_color_for_mspt(mspt: f64) -> NamedColor {
    if mspt < 30.0 {
        NamedColor::Green
    } else if mspt < 45.0 {
        NamedColor::Yellow
    } else {
        NamedColor::Red
    }
}

/// Manages players subscribed to the live `/tpsbar` performance bossbar.
pub struct TpsBarManager {
    viewers: DashSet<Uuid, FxBuildHasher>,
}

impl Default for TpsBarManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TpsBarManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            viewers: DashSet::default(),
        }
    }

    /// Toggles `/tpsbar` for `player`, returning `true` when enabled and `false` when disabled.
    pub fn toggle(&self, player: &Player, server: &Server) -> bool {
        let uuid = player.gameprofile.id;
        if self.viewers.remove(&uuid).is_some() {
            player.remove_bossbar(TPSBAR_UUID);
            return false;
        }
        self.viewers.insert(uuid);
        let (title, health, color) = Self::build_state(server);
        let bossbar = Bossbar {
            uuid: TPSBAR_UUID,
            title,
            health,
            color,
            division: BossbarDivisions::NoDivision,
            flags: BossbarFlags::empty(),
        };
        player.send_bossbar(&bossbar);
        true
    }

    /// Removes a player from `/tpsbar` tracking on disconnect.
    pub fn remove_player(&self, uuid: Uuid) {
        self.viewers.remove(&uuid);
    }

    /// Returns `true` when no players currently have `/tpsbar` enabled.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.viewers.is_empty()
    }

    /// Pushes updated performance metrics to every subscribed viewer.
    pub fn update_all(&self, server: &Server) {
        if self.viewers.is_empty() {
            return;
        }
        let (title, health, color) = Self::build_state(server);
        for entry in self.viewers.iter() {
            if let Some(player) = server.get_player_by_uuid(*entry.key()) {
                player.update_bossbar_title(&TPSBAR_UUID, title.clone());
                player.update_bossbar_health(&TPSBAR_UUID, health);
                player.update_bossbar_style(&TPSBAR_UUID, color, BossbarDivisions::NoDivision);
            }
        }
    }

    fn build_state(server: &Server) -> (TextComponent, f32, BossbarColor) {
        let max_tps = server.basic_config.tps as f64;
        let mspt = server.get_mspt();
        let tps = server.get_tps().min(max_tps);
        let rss = process_rss_bytes();
        let (tx_bps, rx_bps) = server.bandwidth.rates();
        let color = bar_color_for_mspt(mspt);
        let text_color = text_color_for_mspt(mspt);
        let health = if mspt.is_finite() {
            (mspt as f32 / 50.0).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let title = TextComponent::text("TPS: ")
            .add_child(TextComponent::text(format!("{tps:.1}")).color_named(text_color))
            .add_child(TextComponent::text(" | MSPT: ").color_named(NamedColor::Gray))
            .add_child(TextComponent::text(format!("{mspt:.1}ms")).color_named(text_color))
            .add_child(TextComponent::text(" | RAM: ").color_named(NamedColor::Gray))
            .add_child(TextComponent::text(format_ram(rss)).color_named(NamedColor::Aqua))
            .add_child(TextComponent::text(" | TX: ").color_named(NamedColor::Gray))
            .add_child(
                TextComponent::text(format!(
                    "{} ({})",
                    format_rate(tx_bps),
                    format_mbps(tx_bps)
                ))
                .color_named(NamedColor::White),
            )
            .add_child(TextComponent::text(" | RX: ").color_named(NamedColor::Gray))
            .add_child(TextComponent::text(format_rate(rx_bps)).color_named(NamedColor::White));
        (title, health, color)
    }
}
