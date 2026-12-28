# Beetroot Roadmap & Optimization Plan

**Target:** High-concurrency Minecraft events (especially 500–2,500+ player Civ events) on dedicated hardware with plenty of threads and RAM.
**North-Star Goal:** Lock **20.0 TPS with breathing room** across **every** 1,000-player scenario (clustered, spread, 100 towns/groups, Civ teams, chunk gen/load, join storms, heavy entities, and edge cases) AND keep bandwidth cleanly **under 1 Gbps (< 111.5 MB/s)** — then scale up to **1,500 → 2,000 → 2,500 players**.
**Golden Rule:** **Main gameplay tick (`20.0 TPS` + spike buffer) ALWAYS takes priority over background chunk generation/loading.**
**Philosophy:** Upstream Pumpkin optimizes for minimal RAM and conservative CPU usage. **Beetroot trades RAM freely for raw throughput, low MSPT, and locked 20 TPS**, keeping the **main gameplay tick single-threaded** for stability and plugin compatibility while parallelizing worldgen, IO, compression, random-tick sampling, packet framing/flushing, viewer-centric gathering, and independent entity regions safely around it.

---

## Status: 29 / 29 Remote Scenarios Locked at `20.00 TPS` & `< 1 Gbps`!

Every single benchmark — including all original scenarios, Civ-event town/team scenarios, chunk-border flying at 1,000 players, join storms, 5,000 crammed mobs, AND the 3 new **built-in Simple Voice Chat stress tests (500–1,000 players with 50–150 simultaneous 50 Hz talkers)** — now runs at **locked `20.00 TPS`** and **under `1 Gbps`** remotely over 1 Gbps LAN (`7800X3D` server ↔ `192.168.0.126` bot host).

### Final Remote Benchmark Results (`beetroot_final_lto_remote_default.json`)

| Scenario | TPS (Stock → Beetroot) | MSPT (Stock → Beetroot) | Ch/s (Stock → Beetroot) | CPU% (Beetroot) | Top1 Thread | TX MB/s (Stock → Beetroot) | RSS MB (Beetroot) |
| :--- | :--- | :--- | :--- | ---: | :--- | :--- | ---: |
| `01_idle` | 20.00 → **20.00** | 0.1 → **0.1 ms** | — → 0.0 | 1% | 0.5% | 0.0 → **0.0** | 92 |
| `02_cluster_100` | 20.00 → **20.00** | 9.0 → **2.4 ms** | 2,197 → 2,230 | 34% | 4.1% Simulation-0 | 15.5 → **13.5** | 426 |
| `03_cluster_250` | 20.00 → **20.00** | 23.5 → **4.5 ms** | 5,506 → 4,577 | 70% | 7.1% Simulation-0 | 48.1 → **31.0** | 665 |
| `04_cluster_500` | 7.40 → **20.00** | 136.8 → **9.5 ms** (**14.4×**) | 11,485 → 4,395 | 163% | 14.7% Simulation-0 | 129.7 → **42.9** | 1,071 |
| `05_cluster_1000` | 3.18 → **20.00** | 329.9 → **29.2 ms** (**11.3×**) | 7,862 → 4,432 | 557% | 37.0% Simulation-0 | 159.9 → **81.4** | 1,963 |
| `06_spread_100` | 20.00 → **20.00** | 7.1 → **10.9 ms** | 88.6 → **283.9** (**3.2×**) | 841% | 96.4% ChunkGen-0 | 0.6 → **1.8** | 1,982 |
| `07_spread_250` | 20.00 → **20.00** | 11.2 → **16.3 ms** | 893.9 → 245.9 | 836% | 90.9% ChunkGen-1 | 5.8 → **1.6** | 2,649 |
| `08_spread_500` | 19.40 → **20.00** | 35.5 → **20.9 ms** | 3,490 → 209.3 | 840% | 83.4% ChunkGen-0 | 33.5 → **1.5** | 3,798 |
| `09_spread_1000` | 5.73 → **20.00** | 185.5 → **28.1 ms** (**6.6×**) | 10,701 → 62.0 | 753% | 71.4% ChunkGen-0 | 128.6 → **0.5** | 5,888 |
| `10_entities_1500` | 20.00 → **20.00** | 12.7 → **12.8 ms** | 0.0 → 23.0 | 80% | 22.2% Simulation-0 | 4.1 → **3.0** | 316 |
| `11_chunk_gen_20` | 20.00 → **20.00** | 21.7 → **8.2 ms** | 452.0 → 437.7 | 843% | 97.2% ChunkGen-1 | 2.7 → **2.5** | 1,322 |
| `12_chunk_load_20` | 19.97 → **20.00** | 44.0 → **14.3 ms** (**3.1×**) | 972.3 → 654.4 | 853% | 88.7% ChunkGen-0 | 5.8 → **3.9** | 2,372 |
| `13_chunk_gen_100` | 20.00 → **20.00** | 5.0 → **8.9 ms** | 1.9 → **195.2** (**103×**) | 781% | 88.8% ChunkGen-1 | 0.0 → **1.0** | 1,655 |
| `14_chunk_load_100` | 20.00 → **20.00** | 3.9 → **9.2 ms** | 13.3 → **257.6** (**19×**) | 789% | 89.1% ChunkGen-4 | 0.3 → **1.5** | 1,843 |
| `15_chunk_load_500` | — → **20.00** | — → **20.1 ms** | — → **2,017.9** | 844% | 82.4% ChunkGen-0 | — → **15.5** | 2,664 |
| `16_groups_1000` | — → **20.00** | — → **27.6 ms** | — → **1,673.3** | 926% | 87.0% ChunkGen-0 | — → **11.6** | 5,635 |
| `16_groups_1000_load` | — → **20.00** | — → **36.5 ms** | — → **1,491.7** | 800% | 60.9% ChunkGen-0 | — → **11.0** | 7,850 |
| `17_spread_1000` | — → **20.00** | — → **29.9 ms** | — → 71.5 | 764% | 61.5% ChunkGen-0 | — → **0.6** | 6,987 |
| `18_cluster_1000_steady` | — → **20.00** | — → **15.8 ms** | — → **4,488.9** | 318% | 24.6% Simulation-0 | — → **65.8** | 1,996 |
| `19_entities_3000` | — → **20.00** | — → **19.8 ms** | — → 54.8 | 137% | 32.1% Simulation-0 | — → **8.0** | 356 |
| `20_join_storm_1000` | — → **20.00** | — → **30.6 ms** | — → **4,299.5** | 484% | 41.4% Simulation-0 | — → **80.2** | 1,934 |
| `21_chunk_border_500` | — → **20.00** | — → **20.4 ms** | — → **1,944.8** | 631% | 55.2% ChunkGen-0 | — → **11.3** | 2,409 |
| `22_civ_teams_1000` | — → **20.00** | — → **13.2 ms** | — → **3,880.9** | 175% | 22.6% Simulation-0 | — → **26.9** | 2,406 |
| `23_chunk_border_1000` | — → **20.00** | — → **25.0 ms** | — → **2,367.6** | 938% | 92.5% ChunkGen-2 | — → **14.2** | 3,976 |
| `24_combat_mobs_500` | — → **20.00** | — → **8.5 ms** | — → **3,842.0** | 109% | 14.1% Simulation-0 | — → **26.4** | 1,518 |
| `25_entities_5000` | — → **20.00** | — → **29.5 ms** | — → 58.1 | 202% | 50.9% Simulation-0 | — → **11.7** | 366 |

### Phase 16 Built-in Simple Voice Chat + New `80/200/8` Crowd LOD Results (`beetroot_phase16b_voice_default.json`, `LTO=off`)

| Scenario | TPS | MSPT (avg) | Voice Connected | Voice Packets Routed | MC TX + Voice UDP TX | Top1 Thread | RSS MB |
| :--- | ---: | ---: | ---: | ---: | :--- | :--- | ---: |
| `26_voice_cluster_500` (50 talkers) | **20.00** | **11.3 ms** | 500 / 500 | 2.62M | `57.3 + 9.9` = **67.2 MB/s (538 Mbps)** | 15.2% Simulation-0 | 1,085 |
| `27_voice_cluster_1000` (100 talkers) | **20.00** | **16.8 ms** | 1,000 / 1,000 | 3.79M | `108.3 + 10.0` = **118.3 MB/s (947 Mbps)** | 21.8% Simulation-0 | 2,537 |
| `28_voice_teams_1000` (150 talkers) | **20.00** | **16.4 ms** | 1,000 / 1,000 | 8.74M | `31.5 + 24.0` = **55.5 MB/s (444 Mbps)** | 26.5% Simulation-0 | 2,407 |
| `04_cluster_500` (`80/200/8` LOD) | **20.00** | **9.8 ms** | — | — | **58.8 MB/s (470 Mbps)** | 16.2% Simulation-0 | 1,067 |
| `05_cluster_1000` (`80/200/8` LOD) | **20.00** | **31.7 ms** | — | — | **109.0 MB/s (872 Mbps)** | 43.8% Simulation-0 | 2,011 |
| `18_cluster_1000_steady` (`80/200/8`) | **20.00** | **17.2 ms** | — | — | **99.6 MB/s (797 Mbps)** | 28.1% Simulation-0 | 2,035 |
| `20_join_storm_1000` (`80/200/8`) | **20.00** | **31.4 ms** | — | — | **110.9 MB/s (887 Mbps)** | 49.6% Simulation-0 | 1,987 |
| `22_civ_teams_1000` (`80/200/8`) | **20.00** | **14.2 ms** | — | — | **29.4 MB/s (235 Mbps)** | 24.1% Simulation-0 | 2,408 |

### Phase 19 — Full 5-Server Remote Rematch (`rematch-beetroot-vs-all.md`, `view=8, sim=4`, 1 Gbps LAN)

| Scenario | **Beetroot (LTO)** | Stock Pumpkin 0.3.1 | Calcite v1.0.2 | ShreddedPaper 26.3-19 | Paper 26.4.1-93 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`04_cluster_500`** | **20.00 TPS / 8.7 ms** (46.9 MB/s, 1.06 GB) | 7.08 TPS / 141.3 ms (111.6 MB/s, 6.93 GB) | 20.00 (11.8 ext) / 18.7 ms (111.7 MB/s) | 20.00 TPS / 38.1 ms (73.8 MB/s, 5.85 GB) | 3.60 TPS / 1,206 ms (281/500) |
| **`05_cluster_1000`** | **20.00 TPS / 19.4 ms** (78.6 MB/s, 1.98 GB) | OOM / 20.25 GB (10.95 ext) | 15.88 (9.15 ext) / 71.8 ms (111.4 MB/s) | 9.44 TPS / 106.3 ms (97.1 MB/s, 12.19 GB) | 3.40 TPS / 2,542 ms (304/1000) |
| **`22_civ_teams_1000`** | **20.00 TPS / 9.8 ms** (31.0 MB/s, 2.35 GB) | 5.60 TPS / 178.7 ms (111.2 MB/s, 6.46 GB) | 13.86 (10.4 ext) / 119.2 ms (111.4 MB/s) | 20.00 TPS / 41.6 ms (98.2 MB/s, 7.27 GB) | 0.80 TPS / 7,014 ms (365/1000) |
| **`06_spread_100`** | **20.00 TPS / 9.3 ms** (316.7 ch/s, 2.45 GB) | 20.00 TPS / 8.1 ms (96.2 ch/s, 1.76 GB) | 2.28 TPS / 157.0 ms (798.8 ch/s) | 20.00 TPS / 15.4 ms (137.6 ch/s, 6.27 GB) | 9.92 TPS / 41.0 ms (126.1 ch/s) |
| **`09_spread_1000`** | **20.00 TPS / 27.0 ms** (5.29 GB) | 20.00 TPS / 23.2 ms (9.87 GB) | 0.12 TPS / 361.6 ms | 0.42 TPS / 12,240 ms (10.34 GB) | 3.50 TPS / 2,735 ms (294/1000) |
| **`11_chunk_gen_20`** | **20.00 TPS / 6.7 ms** (786 ch/s, 1.38 GB) | 20.00 TPS / 21.6 ms (900 ch/s, 1.12 GB) | 20.00 TPS / 21.4 ms (972 ch/s) | 18.85 TPS / 16.6 ms (433 ch/s, 5.43 GB) | 16.67 TPS / 27.0 ms (468 ch/s) |
| **`12_chunk_load_20`** | **20.00 TPS / 6.0 ms** (**923 ch/s**, 1.92 GB) | 20.00 TPS / 25.7 ms (832 ch/s, 1.87 GB) | 20.00 TPS / 24.6 ms (847 ch/s) | 19.73 TPS / 12.4 ms (833 ch/s, 6.47 GB) | 18.88 TPS / 22.0 ms (918 ch/s) |

---

## Completed Phases

### Phase 1 — Multi-Player Chunk Scheduler Stall & Livelock Fix (`53f5ab1`)
- Switched `chunk_map` to `FxHashMap`, refcounted chunk tickets, split `io_queue` vs `queue` with independent CPU/IO concurrency budgets and backpressure, clamped `eff_level`, added Morton-curve spatial patch batching with 2s focus rotation under heavy spread load, raised `.pump` region cache `64 → 512`, and added `BEETROOT_PROF=1` scheduler profiling.

### Phase 2 & 2.5 — Pre-Framed Chunk Cache, Lock-Free Events & Viewer-Centric Gather (`eb1078f`)
- Lock-free `PacketSentEvent` fast path, larger socket buffers, persistent `content_revision`-checked pre-compressed `EncodedChunk` wire-frame cache.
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
- Remote bot harness (`--remote-bots 192.168.0.126`) eliminating local `mcbot` CPU contention.

### Phases 6 & 7 — `beetroot.yml`, `/beetroot reload`, Tiered LOD, Spatial Player Grid, Paper EAR & Outbound RAM Control (`df479c6`)
- Zero-dependency Paper-style `beetroot.yml` config + live hot-reloadable `/beetroot reload` command.
- Drift-free tiered distance LOD + hide radius for players (`3/6/9` chunks, hide `>9`) and mobs (`2/4/6` chunks, hide `>6`).
- Paper-style halved mob caps + `per-player-mob-spawns` + coarse 8-chunk spatial player grid in `LocalMobCapCalculator`.
- Per-tick immutable two-level `SpatialPlayerGrid` (32-block fine + 128-block coarse cells) replacing O(mobs × players) scans across despawn, target matching, AI goals/sensors, sounds, and particles.
- Paper-style **Entity Activation Range (EAR)** in `beetroot.yml` + zero-alloc `push_entities_no_mob` for standard mobs.
- Parallel Rayon random-tick sampling, `scheduled_chunks_version` cache, soft movement/chunk queue backpressure, and `compression_scratch` shrinking.

### Phase 8 — Drift-Free Delta LOD, Adaptive Crowd LOD, Pufferfish DAB & Scheduler Calmness (`5597b82`)
- Quantized integer `TierAnchor` delta packets (17-byte `CUpdateEntityPosRot` instead of 65-byte `CEntityPositionSync`) + per-viewer adaptive crowd-density LOD (`select_nth_unstable_by`).
- Global `Server::chunk_send_budget_bytes` pacer (`max-chunk-send-mb-per-sec`).
- Pufferfish-style **Dynamic Activation of Brain (DAB)** (`start-distance: 12`, `max-tick-freq: 20`, `activation-dist-mod: 7`).
- Dirty-only `flush_block_entities`, parallel broad-phase for player `push_entities`, calm `io_queue` sort (`2000 ms` when `> 32k` items), and `gc_dirty` flag (unlocked `15_chunk_load_500` by 59×).

### Phase 9 — 2-Pass Deduplicated Chunk Pipeline & Coarse-Region Parallel Entity Ticking (`3f9ddca`)
- True 2-pass deduplicated chunk pipeline (`prepare_chunk_batch_for_tick` → `encode_unique_batch_misses` → `tick_with_prepared_batch`).
- Fast O(N) coarse-region parallel entity ticking (`fast_regions.rs`).
- Spatial player lookups in `mob_spawner.rs` & `trial_spawner.rs`; tuned crowd LOD (`24/64/16` ticks) and `max-chunk-send-mb-per-sec: 25`.

### Phase 10 — Bandwidth & RAM Breakthrough: Sound Throttle, Cramming Cap & Decoupled Crowd LOD (`8ce2f66`)
- Added per-packet-ID byte profiler (`top_packets`) to `mcbot` — unmasked an 80+ MB/s hidden flood in `04_cluster_500` (`ENTITY_POSITION_SYNC`, `SET_ENTITY_MOTION`, and `SOUND` bypassing crowd LOD during cramming).
- Added lock-free per-viewer per-tick sound rate limiter (`max-sounds-per-player-per-tick: 4`), Paper-style `max-entity-collisions: 8`, decoupled metadata/velocity updates from forcing full `CEntityPositionSync`, routed hurt watcher velocity through batched `velocity_dirty`, and shrank `fast_regions` cells from `128 → 32` blocks so 100 towns run in parallel.
- Dropped ALL scenarios cleanly under `1 Gbps` and cut `05_cluster_1000` RAM from `17.1 GB → 1.95 GB`.

### Phase 11 — Async Spawn Batching, Split `EntityIndex` & Zero-Lock Chunk Pairing (`9dc3f1e`)
- Batched off-thread chunk/structure entity spawns via lock-free `SegQueue` + `in_world_tick` guard into one `entities.rcu` at tick start.
- Split `EntityIndex` (`PLAYER_CELL_SIZE = 4.0` vs mob cells) + O(1) `contains_uuid`, deduplicated spawner player positions, zero-lock `update_player_ready_chunks`, spatial `TrackedEntity::update_players`, and context-passing `apply_client_move_for`.

### Phase 12 — Deferred Entity Removals, Incremental `EntityIndex`, Paper Spawn Intervals & Round-Robin Chunk Pacer (`6eb2dc6`)
- Deferred `entities.rcu` removal splices inside `remove_entity_with_reason` during `World::tick`, flushing once after `push` and once after `ent` (with `is_removed()` query filtering and lock-free `Scoreboard::has_entity_state()` fast-path) — eliminated 183 ms despawn rebuild stalls.
- Added O(1) incremental append with epoch tracking to `EntityIndex`.
- Added Paper `bukkit.yml` per-category spawn intervals (`ticks-per-ambient/water/water-ambient/underground-water/axolotl-spawns: 40`) and dense `Vec<MobCounts>` in `LocalMobCapCalculator`.
- Added round-robin budget-gated chunk batch preparation and skipped `encode_batch_shared` when budget is exhausted; wired `apply_client_move_for` in Java play move handlers and removed per-tick `ViewerSet` bitset clones and empty-chunk `FxHashSet` allocations.

### Phases 13 & 14 — Off-Thread Structure Spawn Bounds, Adaptive ChunkGen Backpressure & Scheduled Tick Cap (`06d2956`)
- Precomputed `ChunkData::structure_spawn_bounds` off the main tick thread in `ChunkGen` and `IO-BoundsPrecompute` (eliminated 343 ms main-thread stalls on freshly loaded `.pump` chunks).
- Added configurable `world.max-scheduled-ticks-per-tick: 2048` in `beetroot.yml` threaded into `ChunkTickMerge`/`ChunkTickScheduler` (eliminated 82 ms fluid/block tick load spikes).
- Lowered Linux OS thread priority (`ChunkGen` `nice +10`, `Schedule` `nice +5`) and added fast-attack/smooth-decay EWMA `tick_pressure_ms` adaptive backpressure for `ChunkGen`/`IO` dispatch and `encode_unique_batch_misses`.
- Staggered all 7 mob spawn categories with prime offsets, parallelized `SpawnState::new` (`>= 512` entities), skipped `SpawnState` rebuilds on non-spawning ticks, cached `active_chunks_list`, carried `state_id` in `RandomTickSample`, fast-pathed `in_block_ticking_range`, and parallelized `active`/`dirty`/`flush` block entity passes.

### Phase 15 — Early-Exit Capped Push Queries, 8-Block Mob Cells & Item-Only Merge (`cf19df2`)
- Uncovered O(N²) dense cramming in the new `25_entities_5000` stress test (`56.4 ms` / `16.5 TPS`).
- Shrank `ENTITY_CELL_SIZE` to `8.0`, added zero-sort early-exit `EntityIndex::with_intersecting_push_capped` skipping non-pushable clutter before AABB tests, filtered deferred-removal entities in `push_entities_no_mob`, and switched `ItemEntity::merge_with_neighbours` to `get_entities_of_type_at_box(EntityType::ITEM)`.
- Combined with `LTO=thin`, dropped `25_entities_5000` to **29.5 ms (20.00 TPS)** and locked **26 / 26** remote benchmarks at `20.00 TPS`!

### Phase 16 — Built-in Multi-Threaded Simple Voice Chat, `/perf`, `/tpsbar`, Playtest Fixes & Bandwidth Polish
- **Native Built-in Simple Voice Chat (`crates/pumpkin-core/src/voice/` + `beetroot.yml` `voice-chat:`):**
  - Full native **SVC v21 (`2.7.x` / MC `26.4.1`)** + **v20 (`2.6.x`)** backwards compatibility with **zero audio quality loss** (Opus frames forwarded untouched).
  - Multi-threaded `SO_REUSEPORT` UDP workers (4 MiB socket buffers, zero-alloc per-worker scratch buffers), hardware AES-NI `ring::aead` AES-128-GCM with cached key schedules + monotonic 96-bit nonces, v21 HMAC-SHA256 16-byte handshake nonces, encode-once/encrypt-per-recipient routing, lock-free per-tick `VoiceSpatialSnapshot` 32-block spatial grid (`ArcSwap`), and O(group_size) `group_members` fan-out.
  - Complete feature set: proximity + whispering, groups (`Normal` / `Open` / `Isolated`, passwords, persistent/hidden), spectator interaction & possession, mute/disable states, volume categories (with icons & parents), recording toggle, `force-voice-chat` + login timeout, unencrypted `PING_V1`, TCP/UDP rate limiters, `/voicechat` (alias `/vc`) commands, and configurable **dynamic crowd-aware voice radius** (`crowd-scaling-enabled: true`, `crowd-start-listeners: 16`, `crowd-min-distance: 10.0`, `crowd-max-listeners: 32`).
- **Live Monitoring Commands (`crates/pumpkin-core/src/server/metrics.rs`, `perf.rs`, `tpsbar.rs`):**
  - Lock-free TX/RX byte counters across both Minecraft TCP and Voice UDP + Linux RSS reader.
  - Bare `/perf` snapshot (leaving `/perf start`/`stop` untouched) reporting TPS, MSPT, RAM, live TX/RX bandwidth, player/voice counts, and world chunks/entities/block entities.
  - `/tpsbar` (alias `/tpsb`) toggling a color-coded per-player BossBar updating every second with TPS, MSPT, RAM, and live TX/RX bandwidth.
- **Real-Client 1,001-Player Playtest Fixes & Bandwidth Polish:**
  - Updated default `entity-lod.crowd` to **`80 / 200 / 8`** (verified zero visible teleporting on a real client in a 50×50 box with 1,000 bots).
  - Bypassed global `chunk_send_budget_bytes` for a player's very first chunk batch (`sent_chunks_count() == 0`) so newly joining clients never stall on "Loading terrain" during mass joins.
  - Raised non-hurt watcher velocity threshold (`WATCHER_VELOCITY_MIN_DELTA_SQ = 0.16`) eliminating ~39M unnecessary walking/pushing `SetEntityMotion` packets, skipped redundant `CHeadRot` on mid-distance `half`-tier viewers, and added body-rotation deadzones on `quarter`/`crowd` tiers (`-11.6 MB/s` on 1,000 clustered players with zero visual teleporting).
- **Voice Benchmark Harness (`mcbot` + `pumpkin_bench.py`):**
  - Added full SVC v21 TCP+UDP client + 50 Hz Opus talkers to `mcbot` and 3 new remote voice stress scenarios (`26_voice_cluster_500`, `27_voice_cluster_1000`, `28_voice_teams_1000`), all locked at **20.00 TPS** and **< 1 Gbps** combined TCP+UDP!

### Phases 17 & 18 — Cached 8×8 Centroid Crowd LOD, `max-visible-players`, Visibility Cadence, Spawn Ring Priority & Stability Pass (`8d307e0`)
- Replaced per-player O(N²) Crowd LOD partial sorts with cached 8×8 cell player-centroid cutoffs (`cutoff-update-interval-ticks: 8`), cutting 1,000-player steady MSPT almost in half while keeping bandwidth tight (`78.6 MB/s` on `05_cluster_1000`, `46.9 MB/s` on `04_cluster_500`).
- Added ShreddedPaper-style configurable sub-chunk visibility pairing interval (`visibility-update-interval-ticks: 4`; chunk crossings, joins, teleports, and small worlds `≤ 8` players remain instant).
- Added hot-reloadable `entity-lod.crowd.max-visible-players` (default `0` = unlimited) with 15% boundary hysteresis and spectator-safe quota accounting.
- Added first-dibs initial-spawn 7×7 chunk ring priority in the round-robin chunk pacer so newly joining clients load nearby terrain immediately even on 2,500-player servers.
- Completed a full stability audit & fix pass (11 edge cases fixed across voice TCP rate limiting, spatial range guards, group join/leave races, `/beetroot reload` voice sync, `connection_id` guards, hurt velocity bypass, low-VD spawn rings, and `SeqCst` deferred entity removal) — **100% of workspace tests passing** (`457/457` `pumpkin-world`, `1,607/1,607` `pumpkin-core`, Clippy `-D warnings` clean).

### Phase 20 — Full Beetroot Rebranding Pass (`b58e4e7`)
- Custom 16-line truecolor pixel-art Beetroot ANSI startup banner, `Beetroot` Java F3 client brand, default Java/Bedrock MOTD, Bedrock world/server name, all 25 locale files (`Beetroot %s`), `/version` & `/pumpkin` upstream attribution, crash reports, and disabled upstream Pumpkin telemetry, update checker, and `bug_report` links by default while preserving 100% upstream Pumpkin plugin/WIT/ABI, `pumpkin.toml`, and world compatibility.

### Phase 21 — Built-In Whole-World Flashback Replay Recording, Simple Voice Chat Audio & Config Split
- **Native Omniscient Flashback Server-Side Replay Recorder (`crates/pumpkin-core/src/replay/` + `flashback.yml` + `/replay` / `/flashback`):**
  - Records every loaded chunk and every player/mob at full 20 Hz quality (bypassing Crowd LOD) directly into Flashback-compatible `.zip` archives (`MAGIC = 0xD780E884`, `metadata.json`, `cN.flashback` 5-minute snapshot rollovers, `level_chunk_caches/` with `xxHash64` chunk deduplication, `beetroot_replay.json`).
  - Zero-overhead global `AtomicBool` fast path when idle; dedicated low-priority `Beetroot-Replay-IO` (`nice +5`) background worker thread with bounded lock-free queue, off-thread chunk encoding on cache misses, configurable `max-disk-gb` safety cap, and async ZIP finalization.
  - Lazy per-dimension recording (Nether/End files are only created if a player actually visits them) with tick-aligned zero-padding so late-joining dimensions stay synced to tick `0`, plus cross-dimension entry markers.
  - Full **Simple Voice Chat audio recording** integrated directly into replays: raw Opus mic frames from Beetroot's built-in SVC UDP workers are decoded off the tick thread with pure-Rust `kodecs-opus` into 48 kHz mono PCM `flashback:action/simple_voice_chat_sound_optional` frames (proximity, whisper, spectator locational, and group/static audio, controlled by `record-voice-chat` in `flashback.yml`).
  - Live `/replay` (alias `/flashback`) commands: `start [name]`, `stop`, `pause`, `resume`, `marker <desc>`, `status`, `verify <file>`, and `reload`.
  - **Real-Client Verified in Flashback (`26.4`):** verified smooth playback, instant tick-0 chunk snapshots, `/spreadplayers` dynamic chunk expansion (400 → 1,527 cached chunks across a 440×440 area), markers, and 3D spatial Simple Voice Chat audio (44,962 decoded voice frames, 0 dropped events).
- **Separate Config Files (`beetroot.yml`, `voicechat.yml`, `flashback.yml`):**
  - Split Simple Voice Chat settings out of `beetroot.yml` into standalone `voicechat.yml` (with automatic migration of legacy `voice-chat:` sections from `beetroot.yml`), added `flashback.yml`, and wired `/beetroot reload` to reload all three files cleanly.
- **Fast Dev Iteration Builds:**
  - Added `.cargo/config.toml` (`jobs = 14`, `target-cpu=x86-64-v3`, `lld`) and `[profile.dev]` optimizations (`debug = false`, `incremental = true`, `codegen-units = 64`, `opt-level = 2` on third-party crates).

---

## Next Up & Future Backlog
- **Modified Flashback Fabric Client Fork (Stretch Goal):**
  - Dynamic camera-based chunk and entity loading/unloading in the Flashback editor so huge 50,000+ chunk / 1,000-player whole-world recordings play smoothly without client OOM or stutter.
  - Camera-path lookahead preloading that inspects the camera keyframe path and preloads chunks visible along the entire path (including across cuts/teleports) so editor playback and video exports feel seamless.
- **Block-Placing & Breaking Stress Benchmark (`mcbot` + `pumpkin_bench.py`):**
  - Add a benchmark where hundreds of bots actively place/break blocks in a shared area to test block-change broadcasts, `encoded_chunk_cache` invalidation, lighting, and neighbor updates.
- **Live Client Voice + `/perf` + `/tpsbar` Playtest:**
  - Spin up a live Beetroot server with 1,000 bots (including active SVC voice bots) so you can join with the real Simple Voice Chat client mod and test `/perf`, `/tpsbar`, and crowd voice scaling firsthand.
- **Scale-up ladder:** `1,500 → 2,000 → 2,500` bots (with & without `max-visible-players`).
- **Auto-sized high-RAM unloaded chunk LRU cache** (configurable in `beetroot.yml`, `0 = auto` % of system RAM) for faster re-loading of modified/custom worlds.
- **Vanilla / Paper PvP combat & knockback parity + low-ping feel** (immediate combat/knockback flush, tighter tick-boundary coalescing, `TCP_NODELAY` verification, knockback parity tuning).
