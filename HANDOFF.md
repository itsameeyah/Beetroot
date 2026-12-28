# Beetroot — Agent Handoff Guide

## 1. Project Overview
- **Project:** **Beetroot** — a high-performance Minecraft (`26.4.1`, protocol `779`) server fork of `Pumpkin-MC/Pumpkin` built for massive 500–2,500+ player Civ events on dedicated hardware.
- **Repo:** `/home/meeyah/Projects/Beetroot` (branch `beetroot/main`, forked from upstream `7e06dab`, current HEAD `018f37d`).
- **Roadmap & Full History:** Read `/home/meeyah/Projects/Beetroot/PLAN.md` first — it has Phases 1–20 and all benchmark tables.
- **Core Philosophy:**
  - Keep the **main gameplay tick single-threaded** (for stability and 100% upstream Pumpkin plugin compatibility), while aggressively parallelizing networking, compression, worldgen, IO, entity tracking, voice chat, and independent entity regions around it.
  - **20.00 TPS + breathing room** ALWAYS takes priority over background work. Trading extra RAM for faster MSPT / lower CPU / lower bandwidth is encouraged.
  - **100% upstream Pumpkin compatibility** must be preserved: do **not** rename workspace crates (`pumpkin*`), `pumpkin.toml`, WIT/WASM/native plugin ABI symbols, NBT tags (`PumpkinCustomData`, etc.), or permission namespaces (`pumpkin:*`).

---

## 2. Current State (HEAD `018f37d`)
- **29 / 29 remote benchmarks** locked at **`20.00 TPS`** and **`< 1 Gbps`** over real 1 Gbps LAN (`7800X3D` server ↔ `192.168.0.126` bot host).
- **5-Server Remote Rematch (`view=8, sim=4`, `/home/meeyah/Projects/mc-server-benchmark/rematch-beetroot-vs-all.md`):**
  - Beetroot was the **only** server to lock `20.00 TPS` on all 8 scenarios (`8.7 ms` on 500 clustered, `19.4 ms` / `78.6 MB/s` / `1.98 GB` RAM on 1,000 clustered, `9.8 ms` / `31 MB/s` / `2.35 GB` RAM on 1,000 Civ teams — up to 18× faster than Stock Pumpkin, 12× faster than Calcite, 4–5.5× faster than ShreddedPaper, while Paper collapsed to 0.8–3.6 TPS).
- **All workspace tests green & Clippy `-D warnings` clean** (`1,607/1,607` `pumpkin-core`, `457/457` `pumpkin-world`, plus `pumpkin-config`, `pumpkin-command`, `pumpkin`).
- **Major Beetroot subsystems already built:**
  - `beetroot.yml` hot-reloadable config (`/beetroot reload`): `crates/pumpkin-config/src/beetroot.rs`
  - Built-in multi-threaded **Simple Voice Chat** (`v21` / MC `26.4.1` + `v20` compat, `SO_REUSEPORT` UDP workers, hardware AES-NI `ring`, dynamic crowd-aware voice scaling, `/voicechat` / `/vc`): `crates/pumpkin-core/src/voice/`
  - Live metrics, bare `/perf`, and `/tpsbar` (`/tpsb`) bossbar: `crates/pumpkin-core/src/server/metrics.rs`, `crates/pumpkin-core/src/command/commands/{perf,tpsbar}.rs`
  - Cached 8×8 player-centroid Crowd LOD (`80/200/8`), configurable `max-visible-players` (default `0`), and visibility pairing cadence: `crates/pumpkin-core/src/world/entities/entity_tracker.rs`
  - Full Beetroot rebranding (custom ANSI startup banner, `Beetroot` F3 brand, MOTD, locales, crash reports, upstream telemetry/update checker disabled by default).

---

## 3. Critical Build, Hardware & Lint Rules (Read Before Running Anything!)
1. **LLVM Zen 4 `SIGILL` Bug:** **NEVER** pass `-C target-cpu=native` on this Ryzen 7 7800X3D — LLVM emits broken AVX-512 instructions that crash with `SIGILL`. ALWAYS use:
   ```bash
   RUSTFLAGS="-C target-cpu=x86-64-v3 -C link-arg=-fuse-ld=lld"
   ```
2. **Thread Cap:** Always pass `-j 14` (leaves 2 of 16 threads free for the user's desktop).
3. **Compile Profiles:**
   - Fast dev/test release build: `CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=32 cargo build --release --bin pumpkin -j 14`
   - Production release build: `CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 cargo build --release --bin pumpkin -j 14`
   - Batch related changes before compiling — release builds take ~4–6 minutes!
4. **Strict Clippy Pedantic Lints (`-D warnings`):**
   - Zero `.unwrap()`, `.expect()`, `panic!()`, `todo!()`, `unimplemented!()`, `dbg!()`, `println!()`, `eprintln!()` outside `#[cfg(test)]`.
   - `#![deny(missing_docs)]` is active in `pumpkin-config`.
   - Avoid bare `{ ... }` blocks in functions (triggers `semicolon_outside_block` vs `semicolon_if_nothing_returned`).
   - Run `cargo clippy -p pumpkin-config -p pumpkin-core -p pumpkin --tests -j 14 -- -D warnings` before building.

---

## 4. Benchmarking & Playtest Infrastructure (Preserved — Do NOT Delete)
- **Server machine (local):** AMD Ryzen 7 7800X3D (8c/16t), 30 GiB RAM, IP `192.168.0.72`.
- **Remote bot machine:** `192.168.0.126` (i5-9400F, 6t, passwordless SSH works, connected via 1 Gbps switch; `ulimit -n` soft limit is `1024`).
- **Bot client (`mcbot`):** `/home/meeyah/.gemini/antigravity/scratch/pumpkin-bench/mcbot/` (Go, speaks protocol `779` & `777`, supports `-voice`, `-voice-talk-pct`, `-prefix`, packet profiler). Binary deployed at `192.168.0.126:/tmp/mcbot`.
- **Benchmark harness:** `/home/meeyah/.gemini/antigravity/scratch/pumpkin-bench/pumpkin_bench.py` (always run with `--remote-bots 192.168.0.126`).
- **5-Server Rematch harness & reports:** `/home/meeyah/.gemini/antigravity/scratch/rematch-bench/` and `/home/meeyah/Projects/mc-server-benchmark/`.
- **Live playtest launchers:** `live_playtest.py` (1,000 bots) & `live_playtest_2500.py` (2,500 bots) in `/home/meeyah/.gemini/antigravity/scratch/pumpkin-bench/`.

---

## 5. User Preferences
- Communicate in **plain, natural English** (avoid walls of code jargon).
- When reporting benchmarks, always show **`Stock → Prev → New`** (`S → P → N`) so both cumulative and per-change deltas are clear.
- Don't delete scratch benchmark dirs unless asked.

---

## 6. Next Priority Goal: Built-In Flashback Server-Side Replay Recording
The user wants **native Flashback-compatible server-side replay recording** built directly into Beetroot (like existing Flashback server-side recording mods/plugins, e.g. `Flashback` / `ServerReplay` / `ReplayMod`-style server recorders, targeting the **Flashback** mod `.zip` replay format):
1. **Research the exact Flashback replay file format & existing open-source server-side Flashback recorders** (e.g. `Moulberry/Flashback`, `ServerReplay` / `Flashback` packet recording format: `metadata.json`, chunked binary action/packet stream, snapshots/keyframes, MC `26.4.1` protocol `779` compatibility, optional voice chat audio track if supported by Flashback!).
2. **Design for 1,000+ players with near-zero tick overhead:**
   - Tap outgoing clientbound packets (or a dedicated virtual spectator/chunk-tracker observer per recorded area/player) asynchronously off the main tick thread via lock-free channel + background writer/compressor thread (zstd/gzip) so recording never stalls `Simulation-0`.
   - Configurable in `beetroot.yml` (`replay:` / `flashback:` section) + live `/replay` or `/flashback` commands (`start`, `stop`, `status`, `marker`, etc.).
3. **Verify** by recording a live session (and a 500–1,000 bot stress test) to confirm the output opens cleanly in the Flashback client mod and keeps Beetroot locked at 20.00 TPS!

### Other Backlog Items (See `PLAN.md`)
- Block-placing/breaking stress benchmark (`mcbot` + `pumpkin_bench.py`)
- Live 1,000-bot + Simple Voice Chat + `/perf` + `/tpsbar` client playtest
- Auto-sized high-RAM unloaded chunk LRU cache
- Vanilla/Paper PvP combat & knockback parity + low-ping feel
