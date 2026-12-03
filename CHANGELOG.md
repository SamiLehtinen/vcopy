# Changelog

All notable changes to `vcopy` starting from the initial public binary release (`v0.3.0`) are documented in this file.

## [Unreleased]

## [0.4.3] - 2026-12-03 — Dry-run, prune, flat-mode, and config safety fixes

### Fixed
- **`--dry-run` wrote to the destination** when metadata had to be recovered (a missing `baseline.json`, snapshot manifest, or flat catalog was rebuilt and saved). Recovered metadata is now only saved by non-dry runs; `list`, `verify` and `restore` still rebuild and save it as before.
- **Prune could delete files needed by a kept snapshot** whose manifest could not be read; prune now aborts instead.
- **Flat mode could treat a tracked live file named like a version** (e.g. `notes.v1.txt`) as an orphaned archive left by an interrupted run.
- **Invalid JSON configuration files** were re-read as CLI-format configuration and could produce mangled paths; the JSON parse error is now reported.
- **Self-healing re-copies of missing mirror files** now record the copied size and mtime when the source changes during the copy (as new and modified files already did).
- **`verify` (flat mode)** reports unsafe file names in the manifest instead of following them, and **`restore`** refuses to write through symlinked directories inside the output directory.

## [0.4.2] - 2026-12-01 — Data-safety fixes for interrupted runs, prune, restore, and config parsing

### Changed
- **Snapshot manifest renamed to `.version-history.manifest.json`:** Hierarchical snapshot directories now store their manifest under a reserved name that can never collide with a displaced user file. Legacy `manifest.json` manifests are still read, and are upgraded in place when prune consolidates files into that snapshot.
- **Unreadable source directories abort the sync** (unless `--force`) instead of being treated as deleted.
- **`restore`/`verify` validate `--time`** (`latest` or a `YYYY-MM-DD_HHMMSS` prefix). A target at or after the newest run now restores the live state; previously it silently returned an older snapshot.
- **Restore reports every failed file** and returns non-zero, instead of stopping at the first; `restore` of `latest` now checks each live-mirror file against `baseline.json` (size/CRC32) and reports missing or corrupted files.

### Fixed
- **Interrupted sync retry could overwrite archived originals** with already-updated files. Archived files are never overwritten, a failed copy moves the previous version back into the live mirror, and the snapshot manifest is written before the first file is displaced. Flat mode reuses orphaned `.v<N>` files left by an interrupted run.
- **A source file named `manifest.json`** at the source root lost its previous version (overwritten by the snapshot manifest).
- **Lost or corrupt `baseline.json`** made the newest *historical* manifest act as the live state, so the next sync archived current files over older versions. The live state is now rebuilt by scanning the live mirror.
- **Prune dropped real user files named `*.deleted` and nested `manifest.json` files** needed by older kept snapshots; zero-byte deletion markers no longer truncate an existing file, are not written where a tracked `<name>.deleted` file or folder may need archiving (or where the name would be too long), and empty markers from older releases never replace a recorded file during prune.
- **Config booleans:** `force = no`/`off`/`False` silently meant `true`. Invalid boolean values are now errors and `yes/no/on/off/1/0` are accepted. Unquoted `:`, `#`, `;` and `//` inside values (e.g. `/mnt/backup:2026`, `/backup#1`, `//server/share`) no longer split or truncate them.
- **Existing paths containing glob characters** (e.g. `Album [2020]`) are used literally instead of being expanded as patterns.
- **Flat mode hang** on file names containing `.tmp.` (e.g. `report.tmp.2026.log`).
- **Files growing during backup** recorded the scan-time size, making `verify` report corruption; the copied size is now recorded.
- **`verify`** no longer reports a missing snapshot file after a content-identical 1-second mtime slip.
- **Symlinked directories inside the destination** are refused instead of followed.
- **Long file names** no longer fail because of the staging file name length.
- **macOS PID-lock fallback** treated live locks as stale (no `/proc`); liveness now uses `kill(pid, 0)`.
- **Manifest `fsync` failures** are no longer ignored.

## [0.4.1] - 2026-11-30 — Metadata-first incremental sync, opt-in `--checksum`, & cross-platform cache hints

### Added
- **Opt-in `--checksum` (alias `--crc32`) sync flag & config option:** Forces full source CRC32 comparison even when file size and exact `mtime_ns` match `baseline.json`.
- **Cross-platform one-shot cache eviction (`compute_file_crc32_uncached` & copy hints):**
  - **Linux:** Rolling `1 MiB` `POSIX_FADV_DONTNEED` + `POSIX_FADV_SEQUENTIAL`/`NOREUSE` for `>= 1 MiB` files on `verify`, `--dry-run`, initial destination ingestion, and unchanged CRC32 scans.
  - **macOS:** `fcntl(F_NOCACHE, 1)` (plus `F_RDAHEAD` on readers) for `>= 1 MiB` copies and one-shot CRC32 reads to avoid evicting desktop RAM.
  - **Windows:** `FILE_FLAG_SEQUENTIAL_SCAN` on one-shot CRC32 reads in addition to large file copies.

### Changed
- **Metadata-first incremental sync by default:** Incremental `sync` now skips reading unchanged files when `(size, exact mtime_ns)` match `baseline.json` (reusing the recorded `crc32`), automatically falls back to an uncached CRC32 check within the 2-second FAT32/exFAT timestamp rounding window, and streams CRC32 on the fly during `copy_atomic_with_crc32` so new/modified files are only read once.

## [0.4.0] - 2026-11-23 — Decoupled 3-slot copy pipeline, Windows lock fix & release automation

### Added
- **Decoupled 3-slot ring-buffer copy pipeline (`>= 2 MiB`):** Added `src/copy_pipeline.rs` implementing a persistent single-writer `3 × 1 MiB` reusable heap ring-buffer pipeline for Tier 3 files (`>= 2 MiB`), allowing concurrent source reads and destination writes while keeping `< 1 MiB` (Tier 1, `64 KiB` stack) and `1–2 MiB` (Tier 2, `1 MiB` sync) overhead-free and preserving all `copy_atomic` invariants.

### Fixed
- **Windows advisory lock contention:** Replaced `fs2::FileExt::try_lock_exclusive` on Windows with a `share_mode(0)` + `FILE_FLAG_DELETE_ON_CLOSE` lock handle so concurrent processes reliably detect active locks and clean up `.lock` automatically on exit or crash, and matched `fs2::lock_contended_error()` on Unix.

### Changed
- **CI/CD workflows:** Upgraded `actions/checkout` to `v7` and `softprops/action-gh-release` to `v3` (Node 24 runtime), and configured `release.yml` to publish release notes from `CHANGELOG.md`.

## [0.3.4] - 2026-11-21 — Streaming copy with preallocation, rolling cache eviction & lock cleanup

### Changed
- **Streaming copy with preallocation and rolling page-cache eviction:** Replaced `std::io::copy` in `copy_atomic` with explicit userspace streaming (`64 KiB` buffer for files `< 1 MiB`; `1 MiB` buffer for `>= 1 MiB`) to guarantee no same-filesystem `copy_file_range` reflinks and prevent large backups from evicting active RAM working sets or stalling on dirty-page flushes to external/USB/SMR drives.
  - **Linux:** Uses `posix_fadvise` (`SEQUENTIAL`, `NOREUSE`, and a rolling `1 MiB` `DONTNEED` window) plus best-effort `fallocate(2)` preallocation (avoiding glibc `posix_fallocate(3)` zero-fill overhead on FAT32/exFAT/FUSE).
  - **Windows:** Opens large files with `FILE_FLAG_SEQUENTIAL_SCAN` and best-effort `set_len` preallocation, trimming trailing preallocated bytes if a source shrinks concurrently.
- **Transient lock file cleanup:** `.version-history/.lock` (hierarchical) and `.version-history.lock` (flat) are now automatically removed upon completion or error exit with race-safe handoff, keeping idle backup destinations clean.

### Fixed
- **Concurrent first-run safety check:** Eliminated a TOCTOU race in `is_foreign_populated_directory` when two processes initialize a destination concurrently.

## [0.3.3] - 2026-11-17 — Add -l / --keep-last retention supplement

### Added
- **Keep-last retention supplement (`-l`, `--keep-last <N>`, alias `--last`):** Always keeps the newest `N` snapshots **in addition** to active GFS buckets (`hourly`/`daily`/`weekly`/`monthly`/`yearly`) in both hierarchical and `--flat` modes, preventing burst or irregular backup runs from being pruned too early without discarding long-term GFS history. Supported on the CLI and across all config formats.

## [0.3.2] - 2026-11-16 — Typo-tolerant CLI and config suggestions

### Added
- **Typo-tolerant CLI and config suggestions (`"Did you mean ...?"`):** Added pure-Rust Damerau-Levenshtein matching to suggest corrections for mistyped subcommands (without intercepting real filesystem paths), misplaced or mistyped flags after positional arguments, subcommands passed as flags (`--prune`), and unknown keys or `command` values in CLI, key-value, TOML, and JSON config files.

## [0.3.1] - 2026-11-16 — Add -0 / --no-defaults retention flag

### Added
- **Zero-defaults retention flag (`-0`, `--no-defaults`, aliases `--zero-defaults`, `--no-keep-defaults`):** Defaults any unspecified `--keep-*` GFS retention bucket to `0` instead of `24h / 7d / 4w / 12m / 1y`, making minimal rules like `vcopy prune -0 --daily 7 /dest` concise and unambiguous.

## [0.3.0] - 2026-11-13 — Initial public multi-platform binary release

### Added
- **Initial public multi-platform binary release:** Pre-built static/native release binaries for Linux (`x86_64`, `aarch64` static musl), Windows (`x86_64`, `aarch64`), and macOS (`aarch64`, `x86_64`) with `.sha256` checksums.
- **Browseable, link-free versioned mirrors:**
  - Hierarchical snapshot mode (`.version-history/<YYYY-MM-DD_HHMMSS>/`) and single-directory `--flat` / `--flat-date` modes with 1-based monotonic `.v<N>` versioning and collision disambiguation.
  - Reverse-delta GFS and `--max-versions` (`-n`) pruning consolidation.
  - Point-in-time and partial `restore` (single file, subtree, `-i / --include`), SIMD CRC32 `verify` / `check` (`--quick` with 2-second FAT/exFAT tolerance), `.vcopyignore` / `-e` exclusions, heuristic orphan scan recovery, safety circuit breakers, zero-obfuscation configs, and embedded ASCII/Markdown manuals (`--manual`, `--manual-markdown`).
