<div align="center">

# Beetroot

**A high-performance fork of [Pumpkin](https://github.com/Pumpkin-MC/Pumpkin) built for massive 500–2,500+ player Minecraft events.**

[![License: GPLv3](https://img.shields.io/badge/License-GPLv3-yellow.svg)](https://opensource.org/licenses/gpl-3-0)
[![Minecraft 26.4.1](https://img.shields.io/badge/Minecraft-26.4.1%20(Protocol%20779)-brightgreen.svg)](https://github.com/itsameeyah/Beetroot)
[![Upstream: Pumpkin](https://img.shields.io/badge/Fork%20of-Pumpkin--MC%2FPumpkin-orange.svg)](https://github.com/Pumpkin-MC/Pumpkin)

</div>

---

**Beetroot** is a Rust Minecraft server (`26.4.1`, protocol `779`) forked from [Pumpkin](https://github.com/Pumpkin-MC/Pumpkin) for **large-scale Civ events and high-player-count servers** — where hundreds or thousands of players pack into towns, fight in huge crowds, spread across freshly generated terrain, talk on proximity voice chat, and need the whole event recorded without killing TPS or flooding the network.

Upstream Pumpkin targets minimal RAM and conservative CPU usage. **Beetroot prioritizes locked `20.00 TPS`, low MSPT, and low outbound bandwidth** — keeping the main gameplay tick single-threaded for stability and full upstream Pumpkin compatibility, while parallelizing worldgen, chunk I/O, compression, packet framing, entity tracking, voice chat, replay recording, and independent entity regions around it.

> [!NOTE]
> Beetroot inherits [Pumpkin](https://github.com/Pumpkin-MC/Pumpkin)'s vanilla gameplay coverage (still actively in development upstream) and stays **100% compatible** with upstream `pumpkin.toml`, worlds, and Pumpkin's plugin ecosystem. Upstream telemetry and update-checker calls are disabled by default.

---

## Benchmarks

Tested on an **AMD Ryzen 7 7800X3D** (8c/16t, 30 GiB RAM, NVMe) against a separate bot machine over gigabit LAN (`seed=42424242`, `view-distance=8`, `simulation-distance=4`, 20 GiB cap). Beetroot ran its default config with **zero hidden players** (`max-visible-players: 0`). Paper and ShreddedPaper were tuned with `worker-threads: 8`, `io-threads: 4`, and `netty-threads: 16` (ShreddedPaper also had `maximum-trackers-per-entity: 200` enabled; note that 16 threads with fresh worldgen is below ShreddedPaper's high-core-count target for wide-spread worlds).

### Beetroot vs Stock Pumpkin, Calcite, ShreddedPaper & Paper

Beetroot was the **only** server to stay locked at **`20.00 TPS`** across every scenario:

| Scenario | **Beetroot (LTO)** | Stock Pumpkin 0.3.1 | Calcite v1.0.2 | ShreddedPaper 26.3-19 | Paper 26.4.1-93 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`22_civ_teams_1000`** *(20 teams × 50)* | **20.00 TPS / 9.8 ms**<br>31.0 MB/s · 2.35 GB · 28 ms ping | 5.60 TPS / 178.7 ms<br>111.2 MB/s *(LAN capped)* · 6.46 GB | 13.86 TPS / 119.2 ms<br>111.4 MB/s *(LAN capped)* | 20.00 TPS / 41.6 ms<br>98.2 MB/s · 7.27 GB | 0.80 TPS / 7,014 ms<br>*(365/1,000 joined)* |
| **`05_cluster_1000`** *(1,000 in one crowd)* | **20.00 TPS / 19.4 ms**<br>78.6 MB/s · 1.98 GB · 31 ms ping | **OOM** (`20.25 GB`)<br>10.9 ext TPS · 1,871 ms ping | 15.88 TPS / 71.8 ms<br>111.4 MB/s *(LAN capped)* | 9.44 TPS / 106.3 ms<br>97.1 MB/s · 12.19 GB | 3.40 TPS / 2,542 ms<br>*(304/1,000 joined)* |
| **`04_cluster_500`** *(500 in one crowd)* | **20.00 TPS / 8.7 ms**<br>46.9 MB/s · 1.06 GB · 28 ms ping | 7.08 TPS / 141.3 ms<br>111.6 MB/s *(LAN capped)* · 6.93 GB | 20.00 *(11.8 ext)* / 18.7 ms<br>111.7 MB/s *(LAN capped)* | 20.00 TPS / 38.1 ms<br>73.8 MB/s · 5.85 GB | 3.60 TPS / 1,206 ms<br>*(281/500 joined)* |
| **`06_spread_100`** *(100 spread)* | **20.00 TPS / 9.3 ms**<br>316.7 ch/s · 2.45 GB | 20.00 TPS / 8.1 ms<br>96.2 ch/s · 1.76 GB | 2.28 TPS / 157.0 ms<br>798.8 ch/s | 20.00 TPS / 15.4 ms<br>137.6 ch/s · 6.27 GB | 9.92 TPS / 41.0 ms<br>126.1 ch/s · 8.02 GB |
| **`09_spread_1000`** *(1,000 spread)* | **20.00 TPS / 27.0 ms**<br>5.29 GB · 27 ms ping | 20.00 TPS / 23.2 ms<br>9.87 GB · 40 ms ping | 0.12 TPS / 361.6 ms<br>3,149 ms ping | 0.42 TPS / 12,240 ms<br>10.34 GB | 3.50 TPS / 2,735 ms<br>*(294/1,000 joined)* |
| **`11_chunk_gen_20`** *(20 flying, new)* | **20.00 TPS / 6.7 ms**<br>786 ch/s · 1.38 GB | 20.00 TPS / 21.6 ms<br>900 ch/s · 1.12 GB | 20.00 TPS / 21.4 ms<br>972 ch/s | 18.85 TPS / 16.6 ms<br>433 ch/s · 5.43 GB | 16.67 TPS / 27.0 ms<br>468 ch/s · 4.62 GB |
| **`12_chunk_load_20`** *(20 flying, saved)* | **20.00 TPS / 6.0 ms**<br>**923 ch/s** · 1.92 GB | 20.00 TPS / 25.7 ms<br>832 ch/s · 1.87 GB | 20.00 TPS / 24.6 ms<br>847 ch/s | 19.73 TPS / 12.4 ms<br>833 ch/s · 6.47 GB | 18.88 TPS / 22.0 ms<br>918 ch/s · 4.84 GB |

**Key takeaways:**
- **Up to 18× faster than Stock Pumpkin** on 1,000-player Civ teams (`178.7 ms → 9.8 ms`) and **16× faster** at 500 clustered players, while using **~10× less RAM** in 1,000-player crowds (`20.25 GB OOM → 1.98 GB`).
- **4.2–5.5× faster than ShreddedPaper** on 500–1,000 player crowds and Civ teams while using **3–6× less RAM**, **3× less bandwidth**, and **6× less CPU** — without hiding players or breaking plugins.
- **Dramatically lower network overhead:** where Stock Pumpkin and Calcite maxed out the test gigabit link (`111+ MB/s`) and spiked player ping to 1–3+ seconds, Beetroot ran 1,000 Civ teams at **31 MB/s (248 Mbps)** and 1,000 clustered players at **78.6 MB/s (628 Mbps)** with **28–31 ms** ping.

### Built-In Simple Voice Chat Stress Tests

Tested with 100% of bots connected over encrypted SVC v21 UDP and **50–150 simultaneous 50 Hz Opus talkers** alongside full Minecraft traffic *(measured on an `LTO=off` dev build; `LTO=thin` MSPT is ~10–15% lower)*:

| Scenario | TPS | MSPT (avg) | Voice Connected | Packets Routed | Combined MC + Voice TX | RAM |
| :--- | ---: | ---: | ---: | ---: | :--- | ---: |
| **`26_voice_cluster_500`** *(50 talkers)* | **20.00** | **11.3 ms** | 500 / 500 | 2.62M | `57.3 + 9.9` = **67.2 MB/s** | 1.09 GB |
| **`27_voice_cluster_1000`** *(100 talkers)* | **20.00** | **16.8 ms** | 1,000 / 1,000 | 3.79M | `108.3 + 10.0` = **118.3 MB/s** | 2.54 GB |
| **`28_voice_teams_1000`** *(150 talkers)* | **20.00** | **16.4 ms** | 1,000 / 1,000 | 8.74M | `31.5 + 24.0` = **55.5 MB/s** | 2.41 GB |

Full 29-scenario results and optimization history live in [PLAN.md](./PLAN.md).

---

## Features

### Built-In Multi-Threaded Simple Voice Chat (`voicechat.yml`)
- Native Rust Simple Voice Chat server — no external plugin or proxy needed.
- Supports **SVC v21 (`2.7.x` / MC `26.4.1`)** and **v20 (`2.6.x`)** with **zero audio quality loss** (Opus frames forwarded untouched).
- Multi-threaded UDP workers with hardware-accelerated AES-128-GCM encryption keep voice completely off the main tick thread.
- Full feature set: proximity, whispering, Normal/Open/Isolated/passworded/persistent groups, spectator audio & possession, mute/disable states, volume categories, `force-voice-chat`, and `/voicechat` (`/vc`).
- **Dynamic crowd-aware scaling:** automatically tightens voice radius in dense crowds so huge gatherings stay intelligible and don't spike bandwidth, then expands back to normal when people spread out.

### Built-In Whole-World Flashback Replay Recording (`flashback.yml`)
- Native server-side **[Flashback](https://modrinth.com/mod/flashback)** replay recording built straight into Beetroot — no replay bots or fixed capture areas.
- **Full-quality omniscient capture:** records every loaded chunk and every entity at full 20 Hz (bypassing Crowd LOD so your footage stays crisp).
- **Off-thread I/O:** ~0 overhead when idle; chunk deduplication, periodic snapshot rollovers, and `.zip` packaging all run asynchronously off the tick thread.
- **Voice chat audio included:** decodes built-in Simple Voice Chat Opus packets off-thread directly into Flashback's voice audio format (proximity, whisper, spectator, and group audio).
- **Lazy per-dimension archives:** only creates Nether/End recordings if players actually enter them, synced to the main timeline with cross-dimension markers.

### Crowd, Bandwidth & World Performance (`beetroot.yml`)
- **Adaptive Crowd & Distance LOD:** smoothly scales update frequency for distant players using compact delta packets with zero visible teleporting (verified live on real clients with 1,000+ players), plus an optional `max-visible-players` cap for 2,000+ player events.
- **Deduplicated Chunk Pipeline & Spawn Priority:** encodes each chunk once across all waiting players, paces global chunk bandwidth cleanly, and gives newly joining players first-dibs priority on their initial 7×7 spawn ring so they never stall on "Loading terrain".
- **Tick-First Scheduler:** OS thread priorities and adaptive tick-pressure backpressure make sure heavy chunk generation never drags down the 20 TPS gameplay tick.
- **Paper/Pufferfish-Style World Controls:** Entity Activation Range (EAR), Dynamic Activation of Brain (DAB), configurable mob caps & per-player mob spawns, sound & collision caps, scheduled tick caps, and parallel coarse-region entity ticking.

### Live Monitoring & Hot-Reload Configs
- Three separate YAML configs in the server root (`beetroot.yml`, `voicechat.yml`, `flashback.yml`), all hot-reloadable at runtime with `/beetroot reload`.
- Live `/perf` snapshot and `/tpsbar` (`/tpsb`) bossbar showing real-time TPS, MSPT, RAM, and combined Minecraft + Voice TX/RX bandwidth.

---

## Commands

| Command | Aliases | Description |
| :--- | :--- | :--- |
| `/beetroot reload` | — | Hot-reloads `beetroot.yml`, `voicechat.yml`, and `flashback.yml` |
| `/perf` | — | Live TPS, MSPT, RAM, TX/RX bandwidth, player/voice counts, and world stats *(keeps `/perf start`/`stop` intact)* |
| `/tpsbar` | `/tpsb` | Toggles a live 1-second bossbar with TPS, MSPT, RAM, and TX/RX bandwidth |
| `/voicechat` | `/vc` | Built-in Simple Voice Chat status, ping test, and group commands |
| `/replay` | `/flashback` | `start [name]`, `stop`, `pause`, `resume`, `marker <desc>`, `status`, `verify <file>`, `reload` |

---

## Building from Source

Requires Rust (`rustup`) and **`lld`** (configured as the Linux linker in [`.cargo/config.toml`](./.cargo/config.toml)).

```bash
git clone https://github.com/itsameeyah/Beetroot.git
cd Beetroot

# Fast dev build (feature testing only — not for benchmarks)
cargo build --bin pumpkin

# Fast release build
CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=32 cargo build --release --bin pumpkin

# Production release build (best performance)
CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 cargo build --release --bin pumpkin
```

The binary outputs to `target/release/pumpkin` (or `target/debug/pumpkin`).

> [!TIP]
> **AMD Zen 4 / Ryzen 7000 note:** Avoid `-C target-cpu=native` due to an LLVM AVX-512 `SIGILL` bug. [`.cargo/config.toml`](./.cargo/config.toml) safely defaults to `-C target-cpu=x86-64-v3`.

---

## Roadmap & Credit

- Full optimization log, 29-scenario benchmark tables, and upcoming stretch goals (including a modified Flashback client fork with dynamic camera-based chunk streaming) are tracked in [PLAN.md](./PLAN.md).
- Forked from [**Pumpkin-MC/Pumpkin**](https://github.com/Pumpkin-MC/Pumpkin) and licensed under **GPLv3**. Huge credit to the Pumpkin team and contributors for the underlying Rust server engine.
