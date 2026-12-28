<div align="center">

# Beetroot

**A high-performance fork of [Pumpkin](https://github.com/Pumpkin-MC/Pumpkin) built for massive 500–2,500+ player Minecraft civilization events.**

[![License: GPLv3](https://img.shields.io/badge/License-GPLv3-yellow.svg)](https://opensource.org/licenses/gpl-3-0)
[![Minecraft 26.4.1](https://img.shields.io/badge/Minecraft-26.4.1%20(Protocol%20779)-brightgreen.svg)](https://github.com/itsameeyah/Beetroot)
[![Upstream: Pumpkin](https://img.shields.io/badge/Fork%20of-Pumpkin--MC%2FPumpkin-orange.svg)](https://github.com/Pumpkin-MC/Pumpkin)

</div>

---

**Beetroot** is a Rust Minecraft server (`26.4.1`, protocol `779`) forked from [Pumpkin](https://github.com/Pumpkin-MC/Pumpkin) and engineered specifically for **large-scale Civ events and high-concurrency multiplayer** — where hundreds or thousands of players pack into towns, fight in huge crowds, spread across freshly generated continents, talk on proximity voice chat, and need the entire event recorded at full quality without lagging the server or saturating a 1 Gbps link.

Upstream Pumpkin optimizes for minimal RAM and conservative CPU usage. **Beetroot prioritizes locked `20.00 TPS`, low MSPT, and low outbound bandwidth above everything else** — keeping the main gameplay tick single-threaded for stability and 100% upstream Pumpkin plugin/world compatibility, while aggressively parallelizing worldgen, chunk IO, compression, packet framing, entity tracking, voice chat, replay recording, and independent entity regions around it.

> [!NOTE]
> Because Beetroot is built on top of [Pumpkin](https://github.com/Pumpkin-MC/Pumpkin), upstream Pumpkin's vanilla gameplay coverage is still actively in development. Beetroot preserves **100% compatibility** with upstream `pumpkin.toml`, worlds, and Pumpkin's plugin/WIT/ABI ecosystem while disabling upstream telemetry and update-checker calls by default.

---

## Why Beetroot? (Benchmarks)

All benchmarks below were run over a real **1 Gbps LAN** (`AMD Ryzen 7 7800X3D` 8c/16t, 30 GiB RAM, NVMe SSD ↔ remote bot host `mcbot`) with identical production rules: seed `42424242`, `view-distance=8`, `simulation-distance=4`, `20 GiB` memory cap, and **zero hidden players** (`max-visible-players: 0`, default `beetroot.yml`).

### 5-Server Remote Rematch — Beetroot vs Stock Pumpkin, Calcite, ShreddedPaper & Paper

Beetroot was the **only** server to lock **`20.00 TPS`** across every single scenario:

| Scenario | **Beetroot (LTO)** | Stock Pumpkin 0.3.1 | Calcite v1.0.2 | ShreddedPaper 26.3-19 | Paper 26.4.1-93 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`22_civ_teams_1000`** *(1,000 players in Civ teams)* | **20.00 TPS / 9.8 ms**<br>31.0 MB/s · 2.35 GB · 28 ms ping | 5.60 TPS / 178.7 ms<br>111.2 MB/s *(1 Gbps cap)* · 6.46 GB | 13.86 TPS / 119.2 ms<br>111.4 MB/s *(1 Gbps cap)* | 20.00 TPS / 41.6 ms<br>98.2 MB/s · 7.27 GB | 0.80 TPS / 7,014 ms<br>*(365/1,000 joined)* |
| **`05_cluster_1000`** *(1,000 players in one crowd)* | **20.00 TPS / 19.4 ms**<br>78.6 MB/s · 1.98 GB · 31 ms ping | **OOM** (`20.29 GB` cap)<br>10.9 ext TPS · 1,871 ms ping | 15.88 TPS / 71.8 ms<br>111.4 MB/s *(1 Gbps cap)* | 9.44 TPS / 106.3 ms<br>97.1 MB/s · 12.19 GB | 3.40 TPS / 2,542 ms<br>*(304/1,000 joined)* |
| **`04_cluster_500`** *(500 players in one crowd)* | **20.00 TPS / 8.7 ms**<br>46.9 MB/s · 1.06 GB · 28 ms ping | 7.08 TPS / 141.3 ms<br>111.6 MB/s *(1 Gbps cap)* · 6.93 GB | 20.00 *(11.8 ext)* / 18.7 ms<br>111.7 MB/s *(1 Gbps cap)* | 20.00 TPS / 38.1 ms<br>73.8 MB/s · 5.85 GB | 3.60 TPS / 1,206 ms<br>*(281/500 joined)* |
| **`06_spread_100`** *(100 spread players)* | **20.00 TPS / 9.3 ms**<br>316.7 ch/s · 2.45 GB | 20.00 TPS / 8.1 ms<br>96.2 ch/s · 1.76 GB | 2.28 TPS / 157.0 ms<br>798.8 ch/s | 20.00 TPS / 15.4 ms<br>137.6 ch/s · 6.27 GB | 9.92 TPS / 41.0 ms<br>126.1 ch/s · 8.02 GB |
| **`09_spread_1000`** *(1,000 spread players)* | **20.00 TPS / 27.0 ms**<br>5.29 GB · 27 ms ping | 20.00 TPS / 23.2 ms<br>9.87 GB · 40 ms ping | 0.12 TPS / 361.6 ms<br>3,149 ms ping | 0.42 TPS / 12,240 ms<br>10.34 GB | 3.50 TPS / 2,735 ms<br>*(294/1,000 joined)* |
| **`11_chunk_gen_20`** *(20 players flying, new chunks)* | **20.00 TPS / 6.7 ms**<br>786 ch/s · 1.38 GB | 20.00 TPS / 21.6 ms<br>900 ch/s · 1.12 GB | 20.00 TPS / 21.4 ms<br>972 ch/s | 18.85 TPS / 16.6 ms<br>433 ch/s · 5.43 GB | 16.67 TPS / 27.0 ms<br>468 ch/s · 4.62 GB |
| **`12_chunk_load_20`** *(20 players flying, saved chunks)* | **20.00 TPS / 6.0 ms**<br>**923 ch/s** · 1.92 GB | 20.00 TPS / 25.7 ms<br>832 ch/s · 1.87 GB | 20.00 TPS / 24.6 ms<br>847 ch/s | 19.73 TPS / 12.4 ms<br>833 ch/s · 6.47 GB | 18.88 TPS / 22.0 ms<br>918 ch/s · 4.84 GB |

#### Speedup Highlights
- **Up to 18× faster MSPT than Stock Pumpkin** on 1,000-player Civ teams (`178.7 ms → 9.8 ms`) and **16× faster** on 500 clustered players (`141.3 ms → 8.7 ms`).
- **~10× lower RAM than Stock Pumpkin** in 1,000-player crowds (`20.29 GB OOM → 1.98 GB`) and **3–6× lower RAM than ShreddedPaper** (`7.27–12.19 GB → 1.98–2.35 GB`).
- **4.2–5.5× faster MSPT than ShreddedPaper** on 500–1,000 player crowds & Civ teams, without ShreddedPaper's multi-threaded plugin breakage.
- **No 1 Gbps network collapse:** where Stock Pumpkin and Calcite slam straight into the 1 Gbps wire ceiling (`111+ MB/s`) and cause 2–6 second ping spikes, Beetroot stays at **31 MB/s (248 Mbps)** on 1,000 Civ teams and **78.6 MB/s (628 Mbps)** even when all 1,000 players are standing in one crowd — keeping client ping at **28–31 ms**.

### Built-In Simple Voice Chat Stress Tests (1,000 Players)

All voice tests were run with **100% of players connected over real SVC v21 UDP** (AES-128-GCM encrypted) and **50–150 simultaneous 50 Hz Opus talkers** — while keeping full Minecraft movement & chunks active:

| Scenario | TPS | MSPT (avg) | Voice Connected | Voice Packets Routed | Combined MC TCP + Voice UDP | RSS RAM |
| :--- | ---: | ---: | ---: | ---: | :--- | ---: |
| **`26_voice_cluster_500`** *(50 talkers)* | **20.00** | **11.3 ms** | 500 / 500 | 2.62M | `57.3 + 9.9` = **67.2 MB/s (538 Mbps)** | 1.09 GB |
| **`27_voice_cluster_1000`** *(100 talkers)* | **20.00** | **16.8 ms** | 1,000 / 1,000 | 3.79M | `108.3 + 10.0` = **118.3 MB/s (947 Mbps)** | 2.54 GB |
| **`28_voice_teams_1000`** *(150 talkers)* | **20.00** | **16.4 ms** | 1,000 / 1,000 | 8.74M | `31.5 + 24.0` = **55.5 MB/s (444 Mbps)** | 2.41 GB |

Across the entire **29-scenario remote suite** (including 100-town spread worlds, 1,000-player join storms, chunk-border flying, and 5,000 crammed mobs), Beetroot locks **`20.00 TPS`** on **29 / 29 scenarios**. Full tables live in [PLAN.md](./PLAN.md).

---

## What Sets Beetroot Apart

### 1. Built-In Multi-Threaded Simple Voice Chat (`voicechat.yml`)
No Java mod or external voice proxy required — Beetroot ships a **native Simple Voice Chat server** directly in Rust:
- Full **SVC v21 (`2.7.x` / MC `26.4.1`)** + **v20 (`2.6.x`)** client compatibility with **zero audio quality loss** (Opus frames forwarded untouched).
- Multi-threaded `SO_REUSEPORT` UDP workers, hardware AES-NI (`ring`) AES-128-GCM with cached key schedules, zero-allocation hot-path scratch buffers, and lock-free spatial routing (`ArcSwap`).
- Complete feature parity: proximity & whisper, Normal/Open/Isolated/passworded/persistent groups, spectator audio & possession, mute/disable states, volume categories, `force-voice-chat` timeout, and `/voicechat` (`/vc`) commands.
- **Dynamic Crowd-Aware Voice Scaling:** automatically tightens proximity radius when dozens of players pack into a single area so massive town meetings stay intelligible and stay well under 1 Gbps, then smoothly expands back to full range when crowds disperse.

### 2. Built-In Whole-World Flashback Replay Recording (`flashback.yml`)
Native server-side **[Flashback](https://modrinth.com/mod/flashback)** replay recording built straight into the server — no replay bot, no area-radius compromises, and near-zero tick overhead:
- **Omniscient full-quality capture:** records *every* loaded chunk and *every* active player/mob at full 20 Hz (bypassing Crowd LOD so your cinematics and event footage never suffer from LOD drops).
- **Off-thread async pipeline:** a single `AtomicBool` fast path costs ~1 ns when idle; while recording, a dedicated low-priority `Beetroot-Replay-IO` thread handles `xxHash64` chunk deduplication, 5-minute snapshot rollovers, and background `.zip` packaging without touching `Simulation-0`.
- **Simple Voice Chat audio baked into replays:** raw Opus voice frames from Beetroot's built-in SVC workers are decoded off-thread with pure-Rust `kodecs-opus` directly into Flashback's `simple_voice_chat_sound_optional` 48 kHz PCM format (proximity, whisper, spectator locational, and group/static audio).
- **Smart lazy per-dimension archives:** Nether and End recordings are only created if a player actually visits them during the session, with automatic tick-0 zero-padding and cross-dimension markers so every dimension stays perfectly synced on the timeline.
- **Live `/replay` (`/flashback`) controls:** `start [name]`, `stop`, `pause`, `resume`, `marker <desc>`, `status`, `verify <file>`, and `reload`.

### 3. Aggressive Bandwidth & Crowd Engineering (`beetroot.yml`)
High-player-count events usually die from **bandwidth saturation** long before CPU runs out. Beetroot solves both:
- **Cached 8×8 Centroid Adaptive Crowd LOD + Tiered Distance LOD:** smoothly scales far-away entity update frequency using quantized integer delta packets (17-byte deltas instead of 65-byte full position syncs), with zero visible teleporting (verified live on real clients in 1,000-player crowds) and an optional `max-visible-players` cap with hysteresis.
- **Viewer-Centric Pre-Framed Gather & Dense Bitsets:** replaces per-viewer packet encoding and O(N²) visibility maps with pre-framed batches and L2-resident bitsets (`40 MB → 128 KB`).
- **2-Pass Deduplicated Chunk Pipeline & Global Bandwidth Pacer:** encodes each chunk once across all waiting players, caches pre-compressed wire frames by `content_revision`, gives joining players first-dibs priority on their initial 7×7 spawn ring (never stuck on "Loading terrain"), and enforces a configurable global `max-chunk-send-mb-per-sec` ceiling.
- **Per-Viewer Sound Limiter & Cramming Controls:** prevents crowded brawls from flooding 80+ MB/s of sound and micro-push velocity packets (`max-sounds-per-player-per-tick`, `max-entity-collisions`).

### 4. Massive-World Engine & Tick-Priority Architecture
- **Golden Rule:** the main `20.00 TPS` gameplay tick always takes priority over background chunk generation/IO via OS thread priority (`nice +10` ChunkGen / `nice +5` IO & Replay) and fast-attack EWMA tick-pressure backpressure.
- **Zero-Stall World Systems:** Morton-curve chunk scheduling, off-thread structure spawn-bound precomputation, configurable `max-scheduled-ticks-per-tick`, deferred entity removal splices, split 4-block player / 8-block mob `EntityIndex`, Paper-style **Entity Activation Range (EAR)**, Pufferfish-style **Dynamic Activation of Brain (DAB)**, parallel random-tick sampling, and 32-block coarse-region parallel entity ticking (so 100 towns tick concurrently).

### 5. Built-In Live Telemetry & Separate Hot-Reloadable Configs
- **Three clean config files** in the server root, all hot-reloadable at runtime with `/beetroot reload`:
  - `beetroot.yml` — core performance, chunk pacing, EAR/DAB, mob caps, and Crowd LOD
  - `voicechat.yml` — built-in Simple Voice Chat settings and crowd scaling
  - `flashback.yml` — built-in Flashback replay recorder settings (including `record-voice-chat` and `max-disk-gb`)
- **Live `/perf` & `/tpsbar` (`/tpsb`) commands:** instant snapshot or live color-coded bossbar displaying TPS, MSPT, RAM usage, and live Minecraft TCP + Voice UDP TX/RX bandwidth in real time.

---

## Commands Added in Beetroot

| Command | Aliases | What it does |
| :--- | :--- | :--- |
| `/beetroot reload` | — | Hot-reloads `beetroot.yml`, `voicechat.yml`, and `flashback.yml` without restarting |
| `/perf` | — | Prints live TPS, MSPT, RAM, TCP/UDP TX & RX bandwidth, player/voice counts, and chunk/entity totals *(leaves `/perf start`/`stop` intact)* |
| `/tpsbar` | `/tpsb` | Toggles a live per-player bossbar updating every second with TPS, MSPT, RAM, and bandwidth |
| `/voicechat` | `/vc` | Manage built-in Simple Voice Chat status, testing, and player voice state |
| `/replay` | `/flashback` | `start [name]`, `stop`, `pause`, `resume`, `marker <desc>`, `status`, `verify <file>`, `reload` |

---

## Building from Source

Requires a recent Rust toolchain (`rustup`) and `lld` (recommended for fast linking).

```bash
git clone https://github.com/itsameeyah/Beetroot.git
cd Beetroot

# Fast development build (for feature testing, NOT benchmarks)
cargo build --bin pumpkin

# Fast release build (great for testing)
CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=32 cargo build --release --bin pumpkin

# Full production release build (best performance / LTO=thin)
CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 cargo build --release --bin pumpkin
```

The compiled binary is written to `target/release/pumpkin` (or `target/debug/pumpkin`).

> [!TIP]
> **AMD Zen 4 / Ryzen 7000 note:** Avoid passing `-C target-cpu=native` on Zen 4 CPUs due to an LLVM AVX-512 codegen bug that can trigger `SIGILL`. The repo's [`.cargo/config.toml`](./.cargo/config.toml) defaults safely to `-C target-cpu=x86-64-v3` with `lld`.

---

## Roadmap & Upstream Credit

- See [PLAN.md](./PLAN.md) for the full Phase 1–21 optimization log, complete 29-scenario benchmark tables, and upcoming stretch goals (including a **modified Flashback Fabric client fork** with dynamic camera-based chunk streaming and camera-path lookahead preloading for massive whole-world event recordings).
- Beetroot is built on top of [**Pumpkin-MC/Pumpkin**](https://github.com/Pumpkin-MC/Pumpkin) and licensed under **GPLv3**. Huge credit to the Pumpkin team and contributors for the underlying Rust Minecraft server engine!
