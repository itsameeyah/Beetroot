# Beetroot Roadmap & Optimization Plan

**Target:** High-concurrency Minecraft events (especially 500–2,500+ player Civ events) on dedicated hardware with plenty of threads and RAM.
**North-Star Goal:** Lock **20.0 TPS with headroom** on a single 7800X3D (16 threads): **≤ 35 ms MSPT at 500 clustered players** and **≤ 40 ms MSPT at 1,000 players** (10–15 ms spike buffer for joins/events), then scale to **1,500 → 2,000 → 2,500 players at 20.0 TPS** and **< 2 Gbps** (ideally < 1 Gbps) bandwidth.
**Golden Rule:** **Main gameplay tick (`20.0 TPS` + spike buffer) ALWAYS takes priority over background chunk generation/loading.** Minor MSPT trade-offs are only acceptable when they clearly justify themselves and never break 20.0 TPS.
**Philosophy:** Upstream Pumpkin optimizes for minimal RAM and conservative CPU usage (great for dense shared hosting). **Beetroot trades RAM freely for raw processing speed, throughput, and TPS** — if using 40% more RAM buys a 20% speedup, we take it. We keep the **main gameplay tick single-threaded** for plugin stability and zero race-condition bugs, while parallelizing everything safely around it (worldgen, IO, compression, packet framing/flushing, caching).

---

## Completed

### 1. Multi-Player Chunk Scheduler Stall & Livelock Fix (`53f5ab1`)
- **Fixed scheduler CPU bottleneck & ticket scaling:** Switched `chunk_map` to `FxHashMap`, refcounted chunk tickets in `ChunkLoading`, removed redundant per-move `send_change()` calls, batched `check_waiting_tasks()`, raised `.pump` region file cache `64 → 512`, and decoupled `io_queue` re-sorts + dependency GC intervals.
- **Eliminated IO head-of-line blocking & `ProtoChunk` flood:** Split disk reads (`io_queue`) from worldgen (`queue`) with independent CPU/IO concurrency budgets and backpressure (`queue < 1024`) so `Empty` disk reads cannot flood RAM with 100k+ pending `ProtoChunk`s or starve `ChunkGen`.
- **Fixed priority livelock & 13× pyramid overhead:** Clamped `eff_level` to `min_active_level`, and added Morton-curve spatial patch batching with 2s focus rotation under heavy spread-player load (~35+ spread players) so workers amortize the 11×11 dependency pyramid over 13×13 playable patches instead of chasing isolated 1-chunk-wide `r=0` tunnels.
- **Result (Default `vd=10`, even before LTO):**
  - `13_chunk_gen_100`: `1.9 → 178.2 ch/s` (**93.8×**, 20.0 TPS)
  - `14_chunk_load_100`: `13.3 → 164.1 ch/s` (**12.3×**, 20.0 TPS, lower RAM)
  - `06_spread_100`: `88.6 → 322.9 ch/s` (**3.6×**)

---

## Next Up: Phase 2 — Clustered Crowd Tick & Networking Blitz (500–1,000+ Players)

Goal: Fix the pure, vanilla-safe bottlenecks causing Stock Pumpkin to drop to ~7 TPS (`130 MB/s` TX) at 500 clustered players and ~3 TPS (`160 MB/s` TX) at 1,000 clustered players — without degrading visuals or gameplay parity.

1. **Lock-free `PacketSentEvent` fast path (`PluginManager` / `JavaClient`)**
   - Cache an `Arc<AtomicBool>` for `has_packet_sent_handlers` instead of upgrading `Weak<Server>` + checking the plugin handler map ~3M+ times/tick.
2. **Persistent Pre-Compressed Chunk Packet Cache + Async Flush Coalescing**
   - Upstream clears `encoded_chunk_cache` every single tick and only caches uncompressed bytes — causing ~11k+ redundant Zlib compressions/sec and `spawn_blocking` thread storms.
   - Trade RAM for speed: keep a persistent revision-keyed (`ChunkData::content_revision`) cache of **already-compressed & framed** chunk packets, add a 64 KiB `BufWriter`, and coalesce per-tick outbound packets per client.
3. **Eliminate O(N²) `EntityTracker` Lock Convoys & Task Storms**
   - Collapse repeated `seen_by.read()` / `chunk_sender.lock()` acquisitions in `EntityTracker`, avoid unguarded write locks in `remove_player`, index tracked entities by chunk instead of scanning `entity_map`, and remove the per-chunk-crossing `spawn_world_entity_chunks` Tokio task storm.
4. **Tick-Coalesced Entity Movement & Quantized Delta Thresholds**
   - Coalesce player movement broadcasts once per tick in `EntityTracker` and compare quantized protocol deltas (`u8` angles / fixed-point deltas) instead of `f32::EPSILON` (cuts redundant movement/head-rot packet spam while remaining 100% vanilla-identical).
5. **Fast-Path `push_entities` & Collision Velocity Broadcasts**
   - Add a lock-free `ANY_SCOREBOARD_TEAMS` fast path so `push_entities` stops locking `world.scoreboard` up to 1M times/tick when no teams exist, and eliminate redundant `CEntityVelocity` packet floods from crowd nudges.
6. **`EntityIndex` & `EntityIslands` Hot-Path Cleanup**
   - Remove unnecessary `sort_unstable` on single-cell queries, reduce global `players.write()` lock churn on cell crossings, and cut O(E×P) scans in `entity_islands`.

---

## Stretch Goals & Future Backlog

### Benchmarking & Scale-Up Targets
- **New realistic Civ scenario:** Add `1000` players split into `100` clustered groups of `10` (towns/factions) to `pumpkin_bench.py`.
- **Scale ladder (once 1,000 players locks 20.0 TPS):** Push to `1,500 → 2,000 → 2,500` bots at `20.0 TPS` and `< 2 Gbps` (or `< 1 Gbps` to fit over 1 GbE LAN).
- **Offload `mcbot` to LAN machine:** Once 1,500–2,500 local bots compete for 7800X3D CPU with Beetroot, run `mcbot` from the second LAN host (`192.168.0.126` over 1 GbE once TX < 1 Gbps).

### Performance & Hardware Scaling (RAM/Thread-Rich Dedicated Boxes)
- **Thread-priority isolation for `ChunkGen`:** Give `ChunkGen` lower OS thread priority (`nice` / `SCHED_BATCH` on Linux) so big machines can run many worldgen threads without EVER preempting `Simulation` tick threads.
- **Auto-sized high-RAM unloaded chunk LRU cache:** Because `.pump` stores full compressed chunks on disk (and reloads decompress/decode), keep a configurable multi-GB in-memory LRU cache of recently unloaded `Arc<ChunkData>` (auto-sized to a fraction of system RAM by default, e.g. `0 = auto`, with zero Rust GC overhead) for near-instant reloads.
- **UniverseSpigot research takeaways:** Public info is intentionally opaque (closed-source ~$70/version Paper/Purpur fork with Discord vetting, cited at ~400–1,000 players on networks like Hoplite/Boxhunt). Its publicly described pillars map directly onto Beetroot's roadmap: (1) offloaded/low-latency packet I/O & validation, (2) reworked crowd entity tracking + collision/AI throttling, (3) expanded async chunk I/O & allocation reduction, and (4) tuned PvP hit-registration/knockback under load. Unlike UniverseSpigot, Beetroot avoids JVM GC overhead entirely and aims to keep vanilla mechanics intact by default with aggressive crowd optimizations opt-in.
- **Regionalized multithreading (far-future last resort):** Only if single-threaded main tick hits a hard ceiling even after all algorithmic, caching, and networking optimizations — consider ShreddedPaper/Folia-style regionalized ticking for massively spread-out worlds.

### Configuration & Hot-Reload (`beetroot.yml` + `/beetroot reload`)
- **Dedicated Beetroot config (`beetroot.yml`):** Keep all Beetroot-specific optimizations and knobs in a clean, familiar `beetroot.yml` file (grouped by subsystem like Paper/Purpur configs) rather than cluttering Pumpkin's base configs.
- **Hot-reload command (`/beetroot reload`):** Reload `beetroot.yml` live without restarting the server (using atomic/ArcSwap live config snapshots so tick/network threads pick up changes immediately).

### Opt-In Crowd Bandwidth Knobs (Config-Gated via `beetroot.yml`)
- **10 Hz Vanilla Default + Distance-Based Movement LOD (tiered Hz):**
  - Default player position broadcasts to Vanilla/Paper's **10 Hz** (every 2 ticks) to match client 3-tick interpolation without ballooning bandwidth.
  - Configurable quality distance tiers in `beetroot.yml`: **full quality** (20 Hz — e.g. 16–32 blocks / 1–2 chunk radius around you), **normal quality** (10 Hz — Vanilla/Paper default), **half/quarter quality** (5 Hz at far distances), plus optional **adaptive density scaling** (keep higher quality automatically when few players are nearby, step down only in huge crowds).
- **Chunk-border unload hysteresis (vanilla-safe!):** Add a 1-chunk unload buffer (`VD + 1`) + skip re-enqueueing already-sent chunks from `chunk_listener` to eliminate ~75 MB/s of chunk-border strafing ping-pong.
- **Configurable crowd collision limits & push-velocity toggle:** Opt-in collision caps (`max_player_entity_collisions`, `player_push_crowd_threshold`, `broadcast_push_velocity`).

### Gameplay Feel & Combat Parity
- **Vanilla / Paper combat & knockback parity:** Audit and match Vanilla/Paper PvP knockback and hit registration (current Pumpkin knockback feels slightly off).
- **"Lower-ping feel" responsiveness optimizations:** Minimize packet receive → tick → outbound flush latency (e.g., immediate combat/knockback flush, tighter tick-boundary packet coalescing, TCP_NODELAY verification) so PvP feels snappier than standard servers.
