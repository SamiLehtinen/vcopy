# Engineering Specification: `vcopy`

**Version:** 0.4.3  
**Author:** Sami Lehtinen  
**License:** 0BSD  

---

## 1. Overview & System Invariants

`vcopy` is a cross-platform CLI backup and filesystem synchronization tool written in pure Rust and distributed as a single static binary with zero runtime dependencies. It creates directly browseable, uncompressed, link-free filesystem mirrors with full historical point-in-time recovery, optimized for non-snapshotting filesystems (exFAT, FAT32, NTFS, ext4, APFS).

`vcopy` supports two primary operational layouts:
1. **Hierarchical Snapshot Mode (Default):** Live browseable mirror in the root destination directory, with displaced previous file revisions archived under dated snapshot directories in `.version-history/<YYYY-MM-DD_HHMMSS>/`.
2. **Single-Directory Flat Mode (`--flatten`):** All files (current live files and displaced historical revisions) reside directly in a single destination folder. Historical versions are stored with monotonic numbered suffixes (`.v0`, `.v1`, ...), source collisions are disambiguated cleanly, and an append-only JSONL catalog alongside heuristic orphan scan recovery provides robust point-in-time recovery without subdirectories.

### Core System Invariants

* **Zero Links:** Never creates or follows hardlinks, symlinks, or block reflinks. Safely works across external USB drives, FAT32, exFAT, network shares, and filesystems without link support.
* **Directly Browseable Destination:** Files in the destination mirror root are always raw, uncompressed files accessible by standard OS file managers (Windows Explorer, macOS Finder, Linux file managers) without proprietary extractors.
* **Nanosecond Timestamps & CRC32 Integrity:** Overcomes exFAT/FAT32 2-second timestamp drift by persisting exact source nanosecond modification timestamps (`mtime_ns`) and SIMD-accelerated CRC32 checksums in metadata manifests (`baseline.json`, per-snapshot `.version-history.manifest.json`, and `.version-history.manifest.jsonl`). By default, incremental `sync` is metadata-first: files with exact matching `(size, mtime_ns)` reuse their recorded `crc32` without re-reading disk, files whose `mtime_ns` drifted within 2 seconds fall back to an uncached CRC32 check, and new/modified files stream their CRC32 on the fly during `copy_atomic_with_crc32`. Passing `--checksum` (alias `--crc32`) forces full source CRC32 comparison on every file. One-shot CRC32 reads (`verify`, `--dry-run`, initial destination ingestion, and unchanged `--checksum`/slip scans) apply platform cache hints for `>= 1 MiB` files (Linux `POSIX_FADV_SEQUENTIAL`/`NOREUSE`/rolling 1 MiB `DONTNEED`; macOS `fcntl(F_NOCACHE, 1)` + `F_RDAHEAD`; Windows `FILE_FLAG_SEQUENTIAL_SCAN`).
* **Cross-Platform Permission Preservation (`-p / --preserve-permissions`):** Optional tracking of Unix file mode permissions and Windows/DOS readonly attributes. Persisted in snapshot manifests and restored on compatible platforms without encumbering non-POSIX filesystems.
* **Atomic Staging Writes & 3-Tier Streaming Cache Management:** All file copies and manifest writes use temporary staging files (`.<file>.tmp.<pid>.<counter>`) and atomic renames to prevent partial corruption from power failures or abrupt termination. File copies stream explicitly in userspace (never relying on `copy_file_range` reflinks) across three size tiers: (1) `< 1 MiB` uses a synchronous `64 KiB` stack buffer with zero heap allocations or threads; (2) `1 MiB .. 2 MiB` uses a synchronous `1 MiB` heap buffer; (3) `>= 2 MiB` uses a decoupled persistent single-writer `3 × 1 MiB` reusable heap ring-buffer pipeline (`src/copy_pipeline.rs`, serialized behind `OnceLock<Mutex<Option<CopyPipeline<File>>>>` to prevent HDD/USB/SMR multi-stream seek thrashing and allow concurrent reading and writing). Tiers 2 and 3 apply best-effort preallocation and platform cache hints (on Linux: `POSIX_FADV_SEQUENTIAL`, `POSIX_FADV_NOREUSE`, `fallocate(2)`, and a 1 MiB rolling `POSIX_FADV_DONTNEED` window; on macOS: `fcntl(F_NOCACHE, 1)` and `F_RDAHEAD` on readers; on Windows: `FILE_FLAG_SEQUENTIAL_SCAN` and `set_len`) to prevent dirty-page flush stalls.
* **Strict Path, Purge & Safety Circuit Breakers:**
  * **100% Deletion Wipeout Prevention:** Sync operations that would result in deleting 100% of files in a populated destination (e.g. empty or detached source) are blocked by an automatic circuit breaker unless `--allow-empty-source` or `--force` is specified.
  * **Missing / Unmounted Source Check:** Verifies source path existence prior to execution to prevent accidental wipeout from unmounted volumes unless overridden with `--allow-missing-source` or `--force`.
  * **Protected Directory Guards:** Refuses filesystem root (`/`), core system paths (`/etc`, `/usr`, `/bin`, `C:\Windows`, etc.), and user home directory directly (`$HOME`, `~`), as well as foreign non-empty destination directories lacking `vcopy` repository metadata unless overridden with `--allow-existing` or `--force`.
  * Rejects overlapping source/destination paths (`src == dest`, `dest` inside `src`, `src` inside `dest`) and restore paths (`target_out == dest`, `target_out` inside `dest`, `dest` inside `target_out`).
  * Validates all relative manifest paths via `is_safe_relative_path` (forbidding absolute paths, `..`, `.`, and `.version-history` path segments).
  * Enforces strict validation before removing snapshot directories during pruning (requiring 17-byte `YYYY-MM-DD_HHMMSS` format, direct parent containment, and non-symlink verification).
* **Heuristic Orphan Scan Recovery:** In both flat and hierarchical modes, missing or destroyed metadata manifests (per-snapshot `.version-history.manifest.json`, `baseline.json`, `.version-history.manifest.jsonl`) are automatically reconstructed on-the-fly by scanning filesystem contents, `.deleted` markers, and `.v<N>` version numbers.
* **Non-Blocking Resilient Advisory Locking:** Modifying target paths requires an exclusive advisory lock on `.version-history/.lock` (or `.version-history.lock` in flat mode). Lock files are transient and automatically removed when the operation completes. If the underlying filesystem (e.g., exFAT FUSE) does not support POSIX `flock`/`fcntl`, it automatically cleans up the probe lock file and falls back to an atomic PID-file locking mechanism (`.version-history/.pid_lock`).

### Out-of-Scope Workloads

`vcopy` is designed for standard user file trees (mostly static documents, photos, media, source trees, and archives, plus regularly updated small-to-medium files) where direct, extractor-free browseability is required. It intentionally stores whole, uncompressed files without chunk-level deduplication or binary delta patching. Consequently, it is **not** intended for live or large databases, virtual machine disk images, or huge multi-gigabyte files undergoing frequent small in-place edits, where updating a small region would re-copy and archive the entire file.

---

## 2. Directory Layouts & Storage Models

### 2.1 Mode 1: Hierarchical Snapshot Mode (Default)

The live files mirror the source layout at `<destination>/`. Displaced historical revisions and metadata are archived in `.version-history/`:

```text
<destination>/
├── file1.txt                           # Current live mirror of file1.txt
├── photos/
│   ├── img01.jpg                       # Current live mirror of img01.jpg
│   └── img02.jpg
└── .version-history/
    ├── .lock                           # Advisory concurrency lock / pid fallback (transient; removed on completion)
    ├── baseline.json                   # Authoritative manifest of the current live mirror
    ├── 2026-11-09_083000/              # Historical snapshot folder (state at 08:30:00)
    │   ├── .version-history.manifest.json # Full manifest snapshot for 08:30:00
    │   └── file1.txt                   # Displaced version of file1 from 08:30:00
    └── 2026-11-09_090000/              # Historical snapshot folder (state at 09:00:00)
        ├── .version-history.manifest.json # Full manifest snapshot for 09:00:00
        └── photos/
            ├── img02.jpg               # Displaced version of img02 from 09:00:00
            ├── deleted_pic.jpg         # File displaced when deleted later
            └── deleted_pic.jpg.deleted # Zero-byte deletion marker
```

### 2.2 Mode 2: Single-Directory Flat Mode (`--flat`)

All files are stored flat inside `<destination>/` without subfolders. Live files use their base names (with collision disambiguation where needed), and displaced versions receive 1-based monotonic version numbers (`.v1`, `.v2`, ...) or full snapshot timestamps (`YYYY-MM-DD_HHMMSS`, 1-second resolution; sub-second snapshots are not supported) when `--flat-date` is enabled.

```text
<destination>/
├── report.pdf                          # Current live version (report.pdf)
├── report.v1.pdf                       # First displaced revision of report.pdf
├── report.v2.pdf                       # Second displaced revision of report.pdf
├── notes.txt                           # First file with basename notes.txt
├── notes_2.txt                         # Disambiguated basename collision
├── notes_2.v1.txt                      # Displaced revision of notes_2.txt
├── .version-history.lock               # Advisory concurrency lock (transient; removed on completion)
├── .version-history.baseline.json      # Latest live state manifest
└── .version-history.manifest.jsonl     # Snapshot history ledger
```

#### Monotonic Version Naming Convention & GFS Retention
- Monotonic 1-based numbered versions (default):
  - Files with extensions: `<stem>.v<N>.<ext>` (e.g., `document.v1.docx`, `document.v2.docx`).
  - Files without extensions: `<name>.v<N>` (e.g., `Makefile.v1`, `Makefile.v2`).
- Monotonic stability: Numbered versions start at `1`, increment strictly upwards, and are **never renamed** when older or intermediate snapshots are pruned. Renaming version numbers on disk (e.g., shifting `.v3` to `.v2`) would cause massive metadata writes and directory table fragmentation on FAT32 and exFAT filesystems. Instead, snapshots retain immutable mappings in `.version-history.manifest.jsonl`.
- Timestamped revisions (`--flat-date`):
  - When `--flat-date` is active, historical versions are named directly with their 1-second resolution snapshot timestamp: `<stem>.<YYYY-MM-DD_HHMMSS>.<ext>` (e.g., `report.2026-11-09_083000.pdf`). Sub-second snapshots are not supported.

#### Collision Disambiguation Strategy
When multiple source files or subdirectories contribute identical file basenames to the flat destination:
1. First logical path receives `<stem>.<ext>`.
2. Subsequent colliding paths receive a 2-based numeric disambiguation suffix: `<stem>_2.<ext>`, `<stem>_3.<ext>`, ...
3. Live basenames and their historical `.v<N>` variants share the exact same disambiguated stem (e.g., `notes_2.v1.txt`).

#### Orphan File Scan Recovery
If `.version-history.manifest.jsonl` is damaged, missing, or out of sync:
- `vcopy` scans destination filenames matching both the `<base>.v<N>.<ext>` and `<base>.<YYYY-MM-DD_HHMMSS>.<ext>` patterns.
- Groups files by logical identity and reconstructs snapshot associations based on disk `mtime_ns` and CRC32 checksums without risk of datetime arithmetic overflow.

---

## 3. Data Schema & Models

Data models are defined in `src/models.rs`.

### `SnapshotManifest`
Authoritative snapshot manifest persisted in `baseline.json`, `<timestamp>/.version-history.manifest.json` (legacy snapshots: `<timestamp>/manifest.json`, still read), and as line-delimited records in `manifest.jsonl`:
```rust
pub struct SnapshotManifest {
    pub _comment: String,             // Tool provenance & restore guide notice
    pub version: u32,
    pub snapshot_name: String,
    pub snapshot_timestamp: DateTime<Utc>,
    pub sources: Vec<SourceMapping>,
    pub excludes: Vec<String>,
    pub summary: RunSummary,
    pub changes: Vec<FileChange>,
    pub state: Vec<FileState>,
}
```

### `FileState`
Describes the state of an individual file within a snapshot:
```rust
pub struct FileState {
    pub path: String,                 // Logical relative file path
    pub size: u64,                    // File size in bytes
    pub mtime_ns: i64,                // Nanosecond source modification timestamp
    pub crc32: Option<u32>,           // SIMD CRC32 hash (optional during fast checks)
    pub mode: Option<u32>,            // Unix file mode bits (when -p enabled)
    pub readonly: Option<bool>,       // Windows/DOS readonly attribute (when -p enabled)
    pub stored_name: Option<String>,  // Flat mode: live filename in destination root
    pub archive_name: Option<String>, // Flat mode: displaced archived filename (.v<N> or timestamped)
}
```

### `FlatManifest`
Aggregated state representation used for flat single-directory repositories (`.version-history.baseline.json` and `.version-history.manifest.jsonl`):
```rust
pub struct FlatManifest {
    pub _comment: String,
    pub version: u32,
    pub flat_mode: bool,
    pub baseline: SnapshotManifest,
    pub snapshots: Vec<SnapshotManifest>,
}
```

### `FileChange`
Records change telemetry relative to the preceding baseline:
```rust
pub struct FileChange {
    pub path: String,
    pub action: String,               // "new", "modified", "deleted", "restored_missing"
    pub prior_size: Option<u64>,
    pub prior_mtime_ns: Option<i64>,
    pub new_size: Option<u64>,
    pub new_mtime_ns: Option<i64>,
}
```

### `RunSummary`
Telemetry recorded for each sync run:
```rust
pub struct RunSummary {
    pub files_copied: usize,
    pub files_modified: usize,
    pub files_deleted: usize,
    pub bytes_transferred: u64,
}
```

### `SourceMapping`
```rust
pub struct SourceMapping {
    pub source_path: String,
    pub destination_prefix: String,
}
```

---

## 4. Core Algorithms

### 4.1 Sync Engine (`src/sync.rs` & `src/history.rs`)

1. **Path Validation & Lock Acquisition:** Validates source and destination paths via `validate_sync_paths` and acquires an exclusive advisory lock on `.version-history/.lock` (with PID fallback).
2. **Exclude Filter Processing:** Constructs `ExcludeFilter` combining command-line patterns (`-e / --exclude`), files (`--exclude-from`), and auto-discovered `.vcopyignore` files in source trees. Excluded files and directories are pruned from the directory walk and active pattern rules are stored in `manifest.excludes`.
3. **Baseline Ingestion:** Loads `baseline.json` (or reads the latest record from `manifest.jsonl` in flat mode). If no manifest exists and `dest` contains preexisting files, scans `dest` to establish an initial baseline.
4. **Change Detection:** Computes differences by comparing source file metadata (`size`, `mtime_ns`, and `crc32`) against baseline entries:
   - **New:** File present in source, absent in baseline. Copied to destination via atomic staging.
   - **Modified:** File present in both, but `size`, `mtime_ns`, or `crc32` differs. Prior version is archived, and new version copied via atomic staging.
   - **Deleted:** Baseline entry absent from current source paths. Archived or tagged as deleted.
   - **Restored Missing:** Baseline entry matches source, but file is missing from destination disk. Re-copied atomically (self-healing).
5. **Hierarchical Archiving Execution:**
   - Deleted files in destination are moved to `.version-history/<archive_snap>/<path>` and marked with zero-byte `<path>.deleted` (a recovery hint only; omitted when a tracked file or directory has that name, since it may need to be archived at the same location, or when the file name would exceed 255 bytes). Empty parent directories in `dest` are cleaned up.
   - Modified files are moved from `dest/<path>` to `.version-history/<archive_snap>/<path>`.
6. **Flat Archiving Execution:**
   - In `--flat` mode, historical revisions are retained directly in `<destination>/` using monotonic indices `<stem>.v<next>.<ext>` or snapshot timestamps `<stem>.<TIMESTAMP>.<ext>` if `--flat-date` is enabled.
   - Modifying a file moves the existing live `<stem>.<ext>` to the versioned filename, then writes the new file as `<stem>.<ext>`.
   - Deleted files in flat mode retain their existing versioned revisions in `<dest>/` while the live `<stem>.<ext>` file is removed.
   - Appends the snapshot record to `.version-history/manifest.jsonl`.
7. **Manifest Persistence:**
   - On initial sync into an empty destination, writes `baseline.json` without creating an empty snapshot folder.
   - On subsequent syncs with changes, writes the archived snapshot manifest and updates `baseline.json`.
   - In flat mode, also appends the manifest record to `manifest.jsonl`.
   - If zero changes are detected, no files or manifests are written.

### 4.2 Point-in-Time & Partial Restore Engine (`src/restore.rs`)

* **Path Validation:** Rejects overlapping restore destination paths (`target_out == dest`, `target_out` inside `dest`, or `dest` inside `target_out`).
* **Partial Restore Filtering:** Supports optional positional path/pattern or `-i, --include` / `--filter` glob. Matches against full relative paths, directory prefixes, and glob wildcards (`matches_restore_filter`), allowing single file or subtree extraction.
* **Latest Restore:** When restoring `"latest"`, restores matching live mirror files directly to `target_out/` and applies original nanosecond timestamps and permissions (if preserved).
* **Historical Point-in-Time Restore:**
  1. Identifies the closest snapshot $S_k$ at or prior to `--target-time`.
  2. For each matching file in $S_k\text{.manifest.state}$:
     - **Hierarchical Mode:** Searches historical snapshots chronologically starting from $S_k$ for the first displaced file at `<path>`. If never displaced, reads the untouched file from the live mirror `dest/<path>`.
     - **Flat Mode:** Uses the recorded filename in `manifest.jsonl` or queries the scan recovery engine to resolve the exact version file (`<stem>.v<N>.<ext>`, `<stem>.<TIMESTAMP>.<ext>`, or live `<stem>.<ext>`) matching the snapshot timestamp and CRC32.
  3. Writes files atomically to `target_out/` and sets exact nanosecond modification timestamps via `set_file_mtime`. On Unix platforms, restores file mode bits if `-p` metadata is present.

### 4.3 Pruning & Retention Engine (`src/prune.rs`)

* Supports count-based retention (`-n <N>`) and Grandfather-Father-Son (GFS) retention (`--keep-hourly`, `--keep-daily`, `--keep-weekly`, `--keep-monthly`, `--keep-yearly`).
* **Reverse-Delta Consolidation (`preserve_needed_files`):**
  - Evaluates snapshots chronologically (oldest to newest).
  - Before pruning snapshot $S_{\text{prune}}$, locates the immediately preceding kept snapshot $S_{\text{prev\_kept}}$.
  - Any displaced file in $S_{\text{prune}}$ required by $S_{\text{prev\_kept}}$ and not yet present in $S_{\text{prev\_kept}}$ is migrated into $S_{\text{prev\_kept}}$ before removing $S_{\text{prune}}$.
  - In flat mode, historical version files no longer referenced by any surviving snapshot are deleted. Surviving `.vN` files are never renamed or re-indexed (see Monotonic stability above), so gaps in version numbering are expected; point-in-time integrity is preserved via the ledger mappings.
  - Any I/O failure during consolidation aborts pruning before any directory removal.

### 4.4 Integrity Verification & Bit-Rot Detection (`src/verify.rs`)

* Subcommands: `vcopy verify` and `vcopy check`.
* Compares physical destination files against recorded manifests (`baseline.json`, `<snapshot>/.version-history.manifest.json`, and `.version-history.manifest.jsonl`).
* Modes:
  - **Full (default):** Recomputes SIMD-accelerated CRC32 checksums on disk and compares against manifest values, detecting bit-rot or silent data corruption.
  - **Quick (`--quick`):** Compares file existence, size in bytes, and nanosecond modification timestamps without reading file payloads.
* Visual Reporting: Summarizes verified files, corrupted/mismatched files (displaying expected vs. actual CRC32), missing files, and untracked orphan files.
* Returns non-zero process exit code if any corruption or missing file is detected.

### 4.5 Resilient Advisory Locking (`src/lock.rs`)

* Attempts non-blocking advisory locking (`try_lock_exclusive`) on `.version-history/.lock` (hierarchical) or `.version-history.lock` (flat).
* On Unix, verifies `(dev, ino)` of the locked descriptor against the path on disk after locking to prevent stale-inode acquisition during concurrent unlink/unlock handoffs.
* Returns `WouldBlock` error immediately if another process holds the lock, leaving the active holder's lock file intact.
* Removes the lock file automatically when the `BackupLock` guard drops upon operation completion (unlinking before unlock on Unix to prevent inode-unlink races; unlocking and closing the handle before removal on Windows).
* Falls back to `.version-history/.pid_lock` (or `.version-history.pid_lock` in flat mode) with atomic file creation and PID liveness validation if the filesystem returns `Unsupported` / `ENOTSUP` / `ENOSYS` (common on exFAT/FAT32 FUSE mounts), removing the unused `.lock` probe file.

---

## 5. CLI Interface Specification

```text
vcopy [OPTIONS] [SOURCES... DEST]... [COMMAND]

Commands:
  auto     Auto create backup and prune old snapshots (default)
  create   Create a new backup snapshot without pruning
  prune    Prune old snapshots according to retention policy
  restore  Restore files from a specific snapshot or point in time
  verify   Verify integrity of destination files against recorded CRC32 hashes (alias: check)
  list     List all snapshots in destination with summary statistics (alias: ls)
  manual   Display the comprehensive user manual (plain text or markdown) (alias: man)

Options:
  -c, --config <FILE>            Configuration file (CLI flags, key-value, TOML, or JSON)
  -s, --sources <SOURCE>         Explicit source paths (can be specified multiple times or comma-separated)
  -d, --dest <DEST>              Destination directory (overrides positional destination or config)
  -f, --paths-from <PATTERN>     Read source paths from a file, glob pattern, or stdin ('-') (one per line)
                                 Can be specified multiple times or comma-separated
                                 (aliases: --files-from, --sources-from)
  -e, --exclude <PATTERN>        Exclude files/dirs matching glob pattern (multi-value)
      --exclude-from <FILE>      Read exclude patterns from file (one per line)
      --flat                     Single-directory flat mode (all files in destination root) (alias: --flatten)
      --flat-date                Flat mode using timestamped versions (<stem>.<TIMESTAMP>.<ext>)
  -i, --include <PATTERN>        Partial restore filter (alias: --filter)
      --quick                    Fast verification: check existence, size, and mtime without recomputing CRC32
  -p, --perms                    Record and restore Unix mode and Windows readonly permissions (alias: --preserve-permissions)
  -t, --time <TIMESTAMP>         Point-in-time snapshot timestamp or 'latest' for restore/verify (alias: --target-time)
  -F, --force                    Force execution, bypassing safety circuit breakers
      --allow-existing           Allow destination or restore target directory to contain pre-existing foreign files
      --allow-empty-source       Allow empty source without tripping the 100% deletion safety circuit breaker
      --allow-missing-source     Allow missing source paths without aborting the backup run
  -n, --max-versions <N>         Retain only the N newest snapshots (overrides GFS)
  -l, --keep-last <N>            Always keep the newest N snapshots in addition to GFS buckets (alias: --last)
      --keep-hourly <N>          Hourly retention count (default: 24) (alias: --hourly)
      --keep-daily <N>           Daily retention count (default: 7) (alias: --daily)
      --keep-weekly <N>          Weekly retention count (default: 4) (alias: --weekly)
      --keep-monthly <N>         Monthly retention count (default: 12) (alias: --monthly)
      --keep-yearly <N>          Yearly retention count (default: 1) (alias: --yearly)
  -0, --no-defaults              Default unspecified --keep-* retention buckets to 0 (aliases: --zero-defaults, --no-keep-defaults)
      --dry-run                  Simulate actions without writing or deleting files
      --checksum                 Compare source files by CRC32 checksum even when size and exact mtime match (alias: --crc32)
  -v, --verbose                  Enable detailed execution logging
      --manual                   Display the comprehensive user manual in plain text / ASCII man-page format
      --manual-markdown          Display the comprehensive user manual in Markdown format
  -h, --help                     Print help information
  -V, --version                  Print version information
```

### Configuration File Support
Configuration files eliminate format friction by supporting the **exact same flags and parameter names** used on the command-line:

#### 1. Direct CLI Arguments Format (`.conf` or `.args`)
Write options and paths exactly as they appear on the command line:
```text
# vcopy.conf
--sources /home/user/documents
--sources /home/user/photos
--dest /mnt/usb/backup
--flatten
--preserve-permissions
--keep-daily 7
--keep-weekly 4
```

#### 2. Simple Key-Value Format
Write plain `key = value` lines matching CLI options:
```text
# vcopy.conf
dest = /mnt/usb/backup
sources = /home/user/documents, /home/user/photos
flatten = true
preserve-permissions = true
keep-daily = 7
keep-weekly = 4
```

#### 3. TOML and JSON Format
Supports identical kebab-case and snake_case keys:
```toml
# vcopy.toml
dest = "/mnt/usb/backup"
sources = ["/home/user/documents", "/home/user/photos"]
flatten = true
preserve-permissions = true
verbose = false
dry-run = false
checksum = false
max-versions = 10
keep-hourly = 24
keep-daily = 7
keep-weekly = 4
keep-monthly = 12
keep-yearly = 1
```

Precedence: CLI command-line flags and positional arguments always override settings defined in any configuration file.

### Command & Parameter Suggestions (`Did you mean ...?`)
* **CLI Flags & Subcommands:** Uses `clap` suggestions together with pure-Rust Damerau-Levenshtein edit distance (`damerau_levenshtein` / `suggest_closest` in `src/util.rs`) to suggest the closest valid flag or subcommand when an unknown option, trailing flag typo, subcommand-as-flag (e.g., `--prune`), or misspelled subcommand (e.g., `vcopy prun /dest`, `vcopy manul`) is entered. Real existing paths in the current working directory (and runs with `--allow-missing-source` or `--force`) are never intercepted as subcommand typos.
* **Configuration Validation:** Unknown options or invalid `command` values in CLI-style, key-value, TOML, or JSON configuration files are rejected with a `"Did you mean ...?"` suggestion.

---

## 6. Test Suite & Verification

The automated test suite consists of 60 tests covering core functionality, edge cases, and safety invariants:

* `tests/integration_tests.rs`:
  * `test_basic_backup_and_versioning`: Verifies initial mirror sync, subsequent modifications, and historical archiving.
  * `test_deletion_and_marker_creation`: Verifies file deletion tracking and `.deleted` marker generation.
  * `test_multiple_sources_mapping`: Verifies prefixed subdirectories for multi-source backups.
  * `test_multiple_sources_with_flatten`: Verifies `--flatten` mode with multiple sources.
  * `test_flatten_collisions_versioning_and_restore`: Verifies stem disambiguation, `.v0`/`.v1` monotonic versioning, and restore.
  * `test_files_from`: Verifies backward compatibility of `--files-from`.
  * `test_paths_from_file_and_stdin`: Verifies source path ingestion via `--paths-from` (files, folders, stdin `-`, and `--sources-from`).
  * `test_multiple_paths_from_and_glob_masks`: Verifies multiple `-f` parameters, comma-separated lists, and glob pattern expansion (`backups*`).
  * `test_config_file_toml_and_json`: Verifies full parameter ingestion via TOML and JSON configuration files.
  * `test_config_cli_arguments_format`: Verifies configuration files written in direct CLI flags format (`--dest`, `--sources`, `--flatten`).
  * `test_config_key_value_and_kebab_case`: Verifies configuration files written in unquoted key-value format with exact kebab-case CLI names.
  * `test_config_cli_overrides`: Verifies CLI arguments override configuration file values.
  * `test_cli_sources_flag`: Verifies `-s / --sources` flag on CLI.
  * `test_manual_embedded_ascii_and_markdown`: Verifies embedded documentation in ASCII, Markdown, and manual subcommands.
  * `test_manifest_metadata_comment`: Verifies `_comment` tool provenance and restore guidance metadata in JSON manifests.
  * `test_concurrency_lock`: Verifies concurrent execution blocking via `.lock`.
  * `test_no_changes_does_not_create_snapshot`: Verifies no redundant snapshots created when sources are unchanged.
  * `test_dangerous_overlapping_and_root_paths_rejected`: Verifies safety guards on root and overlapping paths.
  * `test_file_to_directory_and_directory_to_file_replacement`: Verifies replacement handling between file types.
  * `test_manifest_path_traversal_ignored`: Verifies directory traversal defense (`..` paths rejected).
  * `test_exclude_system`: Verifies `-e / --exclude`, `--exclude-from`, and `.vcopyignore` ignore filtering and manifest recording.
  * `test_verify_and_bit_rot_detection`: Verifies `vcopy verify` and `vcopy check` bit-rot detection, `--quick` mode, missing files, and non-zero exit codes.
  * `test_flat_date_naming_and_orphan_recovery`: Verifies `--flat-date` naming format and orphan scan recovery with timestamps.
  * `test_orphan_scan_recovery_hierarchical_mode` & `test_orphan_scan_recovery_flat_mode`: Verifies manifest-less orphan scan recovery.
  * `test_total_wipeout_circuit_breaker`, `test_missing_source_path_protection`, & `test_destination_safety_guards`: Verifies safety circuit breakers and protected directory guards.
  * `test_shorter_cli_flags_and_aliases`, `test_stale_pid_lock_recovery`, `test_self_healing_missing_destination_file`, & `test_nested_vcopyignore_and_config_subcommands`: Verifies CLI aliases, lock recovery, self-healing mirror sync, and nested `.vcopyignore`.
  * `test_command_and_parameter_suggestions`: Verifies `"Did you mean ...?"` suggestions for misspelled subcommands, trailing flag typos, subcommands passed as flags, and invalid configuration commands/options while preserving real source paths.
* `tests/prune_tests.rs`:
  * `test_count_based_pruning`: Verifies `-n <N>` snapshot pruning.
  * `test_prune_preserves_older_snapshot_restore`: Verifies reverse-delta consolidation when intermediate snapshots are pruned.
  * `test_flat_pruning_and_consolidation`: Verifies version consolidation and pruning in `--flatten` mode.
  * `test_prune_ignores_non_snapshot_dirs_and_symlinks`: Verifies pruning safety rules on non-snapshot directories.
  * `test_gfs_multi_tier_buckets_and_dry_run`: Verifies multi-tier GFS bucket evaluation and `--dry-run` safety.
  * `test_no_defaults_flag_and_aliases`: Verifies `-0, --no-defaults` (`--zero-defaults`, `--no-keep-defaults`) zeroing unspecified GFS retention buckets and path/numeric safety.
  * `test_keep_last_supplements_gfs_and_aliases`: Verifies `-l, --keep-last` (`--last`) supplementing GFS retention buckets and preserving burst snapshots.
* `tests/restore_tests.rs`:
  * `test_point_in_time_restore`: Verifies exact historical point-in-time file recovery and timestamp preservation.
  * `test_multi_snapshot_restore_with_later_deletions_and_modifications`: Verifies multi-stage modification and deletion recovery.
  * `test_restore_latest`: Verifies restore of current live mirror.
  * `test_restore_permissions_option`: Verifies mode permission preservation and restoration when `-p` is enabled.
  * `test_partial_and_single_path_restore`: Verifies single-file restore, subtree restore, and wildcard glob filtering in hierarchical and flat modes.
  * `test_restore_heuristic_scan_recovery_when_file_moved` & `test_restore_timestamp_prefix_and_safety_guards`: Verifies heuristic file recovery and timestamp prefix matching.
* Unit tests in `src/config.rs`, `src/exclude.rs`, `src/lock.rs`, `src/manual.rs`, `src/restore.rs`, and `src/util.rs`:
  * Config key-value/TOML/JSON parsing, Windows paths, `-0, --no-defaults` aliases, and unknown option suggestions.
  * Pattern matching, directory exclusions, comments, and nested prefix handling.
  * PID lock stale recovery, ASCII manual rendering, restore filter wildcards, Damerau-Levenshtein edit-distance suggestions, and human-readable byte sizing.
