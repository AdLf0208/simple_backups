# Simple Backups — Horizon port

Schedules, writes and prunes on-disk ZIP backups of a server world, with retention, incremental chains and pause controls.

## Overview

Simple Backups is a server mod by ChaoticTrials that schedules on-disk backups of a Minecraft world and keeps a retention window.

This repository is a clean-room Horizon port shipped as one flat `.hmod` package (mod API `0.2`). The backup policy, ZIP writer and deflate support live in the Rust source; no upstream assets or data are carried.

## Original mod

| | |
|---|---|
| Upstream mod | Simple Backups 1.21-4.0.30 (NeoForge 1.21.1) |
| Original authors | ChaoticTrials |
| Port author | AdLf0208 |
| Upstream repository | https://github.com/ChaoticTrials/SimpleBackups |
| Project page | [Modrinth](https://modrinth.com/mod/simple-backups) |
| Port kind | Clean-room Rust rewrite; no upstream assets or data are carried in this package. |

## Features

- **Scheduling** — tick or wall-clock intervals with persisted progress; pause/unpause suppresses only the schedule while a manual backup still runs; an empty-server policy can use its own interval and backup count.
- **Save then backup** — requests a level save, then a worker thread walks the world folder into a `.zip.part`, publishes it as `.zip`, skips `session.lock`, temp files, symlinks and the backups folder, and appends `logs/latest.log` as a flat `backup.log` entry when enabled.
- **Retention** — prunes only archives this port marked itself, or marker-less archives an operator adopted by name, size and SHA-256; `keep` and `max_disk_size` are enforced.
- **Incremental and differential chains** — opt-in chains carry only changed files after a full base, with a manifest naming the base and entries; `/simplebackups merge` folds a chain into one standalone archive.
- **Commands and config** — `/simplebackups backup|status|list|adopt|merge|pause|unpause` at permission level 2, plus `config/simplebackups.toml` with defaults written on first run.
- **Std-only archive writer** — a dependency-free ZIP writer and deflate implementation ships in `src/zip.rs` because SDK mods cannot add registry crates.

### Not yet ported

- Client-side HUD pause banner (a client/UI half outside this server-only logic port), regex ignores (R9 forbids the regex crate), sync-copy mode and disk-space reservation (`blocked(no-disk-space-api)` / harness gap) — see `notes.md`.

## Install

1. Install the [Horizon launcher](https://github.com/horizon-rust/horizon/releases).
2. Download `simplebackups.hmod` from the latest release (or build it below).
3. Add the package to the instance's mods; the launcher checks the manifest pin.

## Compatibility

- Horizon `0a875da91dbb0fdcb7ba8c42c11341aa229af51a` + horizon-mixins `e59da9094f0c2fdda6c627fe9eff22dec6a906f0`, Minecraft Java 26.3
- Mod API `0.2`; package kind `native-mod`; side `both`
- Package file `simplebackups.hmod`; pins are owned by `horizon-mod.toml`.

## Build, test and verification

Validation history is recorded per version in `VALIDATION.md`, `notes.md` and (where present) `RECEIPT.md`; the campaign runs slice acceptance in hosted GitHub Actions and the recorded logs remain the source of truth.

For maintainers inspecting a checkout: `cargo test` runs the pure rules and archive writer; `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, then `cargo horizon-mod build`, `cargo horizon-mod check` and `cargo horizon-mod fits --build <pin>`.

Verification record:
- The ladder, package digest and in-game assertions (including fail-capable counterfactuals where recorded) for each version are in `VALIDATION.md`, `notes.md` and `RECEIPT.md` when present.

## Licensing

**Code licence:** Apache-2.0 — see [`LICENSE`](LICENSE).

**Assets:** No upstream assets or data are carried; the package is the clean-room Rust source and its archive writer.

**Attribution / source:** Simple Backups by ChaoticTrials, Apache-2.0. This port’s own source is Apache-2.0, with copyright 2026 the Horizon porting campaign; upstream provenance is in `LICENSE-NOTICE.md`.

**Files:** `LICENSE`, `LICENSE-NOTICE.md`.

## Links and media

- Upstream repository: https://github.com/ChaoticTrials/SimpleBackups
- Official Modrinth page: https://modrinth.com/mod/simple-backups

**Media policy:** No upstream screenshots or ARR images are copied into this repository; link the official gallery instead or use generated visuals with a recorded licence basis.

## Project guide

- `notes.md` — behaviour, gaps, coverage table and verification record.
- `VALIDATION.md` — ladder and in-game evidence per version.
- `RECEIPT.md` — package digest and exact verification record.
- `REPIN-AUDIT.md` — pin re-cut record.
