# Beetroot Roadmap & Optimization Plan

**Target:** High-concurrency Minecraft events (especially 500–2,500+ player Civ events) on dedicated hardware with plenty of threads and RAM.
**North-Star Goal:** Lock **20.0 TPS with breathing room** across **every** 1,000-player scenario (clustered, spread, 100 towns/groups, chunk gen/load, heavy entities, and edge cases) AND keep steady-state bandwidth cleanly **under 1 Gbps (< 111 MB/s)** — then scale up to **1,500 → 2,000 → 2,500 players**.
**Golden Rule:** **Main gameplay tick (`20.0 TPS` + spike buffer) ALWAYS takes priority over background chunk generation/loading.**
**Philosophy:** Upstream Pumpkin optimizes for minimal RAM and conservative CPU usage. **Beetroot trades RAM freely for raw throughput, low MSPT, and locked 20 TPS**, keeping the **main gameplay tick single-threaded** for stability and plugin compatibility while parallelizing worldgen, IO, compression, random-tick sampling, packet framing/flushing, and viewer-centric gathering safely around it.

---

## Completed

### Phase 1 — Multi-Player Chunk Scheduler Stall & Livelock Fix (`53f5ab1`)
- Switched `chunk_map` to `FxHashMap`, refcounted chunk tickets, split `io_queue` vs `queue` with independent CPU/IO concurrency budgets and backpressure, clamped `eff_level`, added Morton-curve spatial patch batching with 2s focus rotation under heavy spread load, raised `.pump` region cache `64 → 512`, and added `BEETROOT_PROF=1` scheduler profiling.
- **Result:** `13_chunk_gen_100` jumped `1.9 → 178 ch/s` (**94×**), `14_chunk_load_100` `13.3 → 164 ch/s`, `06_spread_100` `88.6 → 323 ch/s`.

### Phase 2 & 2.5 — Pre-Framed Chunk Cache, Lock-Free Events & Viewer-Centric Gather (`eb1078f`)
- Lock-free `PacketSentEvent` fast path, 64 KiB `BufWriter` / 16 KiB `BufReader`, persistent `content_revision`-checked pre-compressed `EncodedChunk` wire-frame cache.
- Viewer-centric parallel `PreFramedBatch` gather in `EntityTracker`, lock-free `Scoreboard::has_teams()`, chunk-bucketed `EntityTracker::chunk_entities`, inline `spawn_world_entity_chunks`, `EntityIndex` sorted-cell fast paths, spatial grid in `entity_islands.rs`, and `BEETROOT_PROF=1` per-phase tick profiling.

### Phase 3 — Hurt-Velocity & Metadata Batching, Single-Lock Pairing & Zero-Clone Push (`56940e1`)
- Routed cramming/hurt watcher velocities and dirty player metadata into the viewer-centric `PreFramedBatch` gather (`vel` dropped `27 ms → 0.3 ms`).
- Single `seen_by.read()` guard per entity in `update_players_from_snapshots`, lock-free move/chunk-send handler flags, zero-`Arc`-clone player `push_entities`, and balanced `ChunkGen` thread count (`cpus / 2`).

### Phase 4 — Dense Viewer Bitset & Chunk Tick Fast Paths (`2f9217c`)
- Compact `Vec<u64>` viewer bitset inside `ViewerSet` (`40 MB → 128 KB`, L2-cache resident).
- Lock-free `World::tracks_statistics()`, single weather/worldborder snapshots per tick, coarse proximity filtering in `tick_chunks`, clear-weather water-only freeze fast path.

### Phase 5 — Bandwidth Blitz & Remote Bot Harness (`dabd31f`)
- 1-chunk client chunk-unload hysteresis buffer (`deferred_unloads`) + `is_chunk_ready` guard on `chunk_listener`.
- Vanilla/Paper 10 Hz (`update_interval = 2`) player movement broadcast + micro-push (`< 0.05` blocks/tick) watcher velocity suppression.
- Remote bot harness (`--remote-bots 192.168.0.126`) eliminating local `mcbot` CPU contention; `05_cluster_1000` locked **20.0 TPS @ 38.9 ms**!

### Phase 6 — `beetroot.yml`, `/beetroot reload`, Tiered Entity/Player LOD & Paper Mob Caps
- Created zero-dependency Paper-style `beetroot.yml` config + live hot-reloadable `/beetroot reload` command.
- Added drift-free tiered distance LOD + hide radius for players (`3/6/9` chunks, hide `>9`) and mobs (`2/4/6` chunks, hide `>6`).
- Added Paper-style halved mob caps + `per-player-mob-spawns` + coarse 8-chunk spatial player grid in `LocalMobCapCalculator`.
- Added soft per-client movement queue backpressure (`max-pending-movement-kb: 1024`).

### Phase 7 — Per-Tick Spatial Player Grid, Paper Entity Activation Range, Parallel Random Ticks & Outbound RAM Control
- Built per-tick immutable two-level `SpatialPlayerGrid` (32-block fine + 128-block coarse cells) replacing O(mobs × players) linear scans across `MobEntity::check_despawn`, `TargetMatch::find_nearest` (killed `players.load_full().to_vec()`!), `TargetPredicate`, `LookAtEntityGoal`, `TemptGoal`, `PlayerSensor`, `TemptingSensor`, `World::get_nearby_players`/`get_nearest_player`, `sounds.rs`, and `particles.rs`.
- Implemented configurable Paper-style **Entity Activation Range (EAR)** in `beetroot.yml` (monsters `32`, animals/villagers `24`, water/misc `16`, raiders `48`, periodic wake-up every `20` ticks) + extended zero-alloc `push_entities_no_mob` to standard mobs.
- Parallelized `Level::get_tick_data` random-tick sampling with Rayon + hoisted per-batch `rng()`, removed `collect_fluid_ticks` DashMap write-locks, eliminated spawner's outer-chunk O(N) fallback and per-attempt `active_chunks`/`worldborder` locks, added configurable `ticks-per-monster-spawns`, `ticks-per-animal-spawns`, and `max-spawn-chunks-per-tick`.
- Added soft chunk-queue backpressure (`max-pending-chunk-kb: 2048`), lowered `MAX_PENDING_BYTES` (`64 → 16 MiB`) and `MAX_FRAME_BATCH_DATA_SIZE` (`2 MiB → 128 KiB`), shrank burst compression scratch buffers, removed mid-tick `encoded_chunk_cache.retain()` lock storms, and skipped movement buffer allocation for congested viewers.
- **Phase 7 Remote Benchmark Highlights (vs Stock Pumpkin 0.3.1):**
  - `04_cluster_500`: `7.40 → 20.00 TPS` | `136.8 → 16.0 ms` (**8.6× faster!**) | `1,530 MB` RSS
  - `05_cluster_1000`: `3.18 → 20.00 TPS` | `329.9 → 35.9 ms` (**9.2× faster!**) | `7,275 MB` RSS (down from `17.1 GB`)
  - `12_chunk_load_20`: `16.57 → 20.00 TPS` (`60.9 → 38.1 ms`, faster than Stock's `44.0 ms`)
  - `06_spread_100`: `19.43 → 20.00 TPS` (`39.9 → 25.8 ms`, `263 ch/s` = 3× Stock)
  - `17_spread_1000`: `10.50 → 19.95 TPS` (`95.6 → 48.4 ms`)
  - `16_groups_1000`: `4.28 → 15.10 TPS` (`235.4 → 66.4 ms`)
  - `16_groups_1000_load`: `1.85 → 3.83 TPS` (`542.5 → 264.1 ms`)

---

## In Progress: Phase 8+ — 20 TPS Everywhere + < 1 Gbps Bandwidth + Edge-Case Hardening

1. **Crush `16_groups_1000_load` (`264 ms → < 35 ms`), `16_groups_1000` (`66 ms → < 35 ms`), and `17_spread_1000` (`48 ms → < 25 ms`):**
   - Profile Phase 7 breakdown (`pkt`, `chk`, `ptick`, `ent`, `trk`, `be`) and eliminate remaining hotspots (e.g., Paper/Pufferfish DAB dynamic brain/goal throttling, entity-island parallelism / `EntityIndex` cell sizing & lock contention, `ChunkSender` batch encoding off-tick or deduped per-chunk encoding, `Schedule` thread bottleneck in `15_chunk_load_500` / `17_spread_1000`).
2. **Drive ALL 1,000-Player Bandwidth Cleanly Under 1 Gbps (< 111 MB/s) & Cut `05_cluster_1000` RAM Further:**
   - Measure steady-state (post-join-chunk-drain) vs join-burst bandwidth on `04_cluster_500` and `05_cluster_1000`!
   - Add Paper-style **adaptive crowd-density LOD / max-tracked-players / chunk-send bandwidth pacing** + **shared spawn/tab-list packet encoding** + optional higher-ratio/faster chunk compression & adaptive movement Hz scaling when many players are within 3 chunks.
3. **Edge-Case Stress Benchmarks (Add to `pumpkin_bench.py`, Test & Fix to 20 TPS / < 1 Gbps):**
   - Heavy entity / mob density (`10_entities_1500` + `18_entities_5000` / `19_combat_cluster_500` / `20_join_storm_1000` / `21_cluster_1000_steady` post-chunk-drain bandwidth test / `22_redstone_items` or `22_spread_250` / `23_chunk_border_strafe_500`).

---

## Future Backlog
- **Auto-sized high-RAM unloaded chunk LRU cache** (configurable in `beetroot.yml`, `0 = auto` % of system RAM).
- **Thread-priority isolation for `ChunkGen`** (`nice` / `SCHED_BATCH` on Linux) so worldgen never preempts `Simulation-0`.
- **Vanilla / Paper PvP combat & knockback parity + low-ping feel** (immediate combat/knockback flush, tighter tick-boundary coalescing, `TCP_NODELAY` verification).
- **Scale-up ladder:** `1,500 → 2,000 → 2,500` bots once all 1,000-player tests + edge cases lock 20.0 TPS under 1 Gbps.
- **Final clean rematch benchmark** (full `lto = "thin"` Beetroot build vs Stock Pumpkin, Calcite, Paper, and ShreddedPaper).
