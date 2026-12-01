use std::fs::{self, File, FileTimes};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::copy_pipeline::CopyPipeline;
use crate::models::SourceMapping;

/// Computes the CRC32 checksum of a file, leaving its pages in the OS page cache.
/// Use this when the file is likely to be read again immediately (e.g. before `copy_atomic`).
pub fn compute_file_crc32(path: &Path) -> io::Result<u32> {
    compute_file_crc32_inner(path, false)
}

/// Computes the CRC32 checksum of a file while hinting to the OS that its pages
/// will not be needed again (rolling `POSIX_FADV_DONTNEED` on Linux for files >= 1 MiB).
/// Use this for one-shot reads such as `verify`, `--dry-run`, or scanning unchanged/baseline files.
pub fn compute_file_crc32_uncached(path: &Path) -> io::Result<u32> {
    compute_file_crc32_inner(path, true)
}

fn compute_file_crc32_inner(path: &Path, drop_cache: bool) -> io::Result<u32> {
    let mut file = open_src_for_copy(path, drop_cache)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let evict_cache = drop_cache
        && file
            .metadata()
            .map(|m| m.len() >= LARGE_FILE_THRESHOLD)
            .unwrap_or(false);
    #[cfg(target_os = "linux")]
    if evict_cache {
        advise_sequential_noreuse(&file);
    }
    #[cfg(target_os = "macos")]
    if evict_cache {
        advise_nocache_macos(&file, true);
    }

    let mut hasher = crc32fast::Hasher::new();
    let mut buffer = [0u8; SMALL_COPY_BUF_SIZE];
    #[cfg(target_os = "linux")]
    let mut total: u64 = 0;
    #[cfg(target_os = "linux")]
    let mut dropped: u64 = 0;

    loop {
        let n = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buffer[..n]);
        #[cfg(target_os = "linux")]
        if evict_cache {
            total += n as u64;
            while total - dropped >= FADVISE_WINDOW_BYTES {
                advise_dontneed(&file, dropped, FADVISE_WINDOW_BYTES);
                dropped += FADVISE_WINDOW_BYTES;
            }
        }
    }

    #[cfg(target_os = "linux")]
    if evict_cache && total > dropped {
        advise_dontneed(&file, dropped, total - dropped);
    }

    Ok(hasher.finalize())
}

pub fn normalize_rel_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

pub fn is_safe_relative_path(rel_str: &str) -> bool {
    if rel_str.is_empty() || rel_str.starts_with('/') || rel_str.starts_with('\\') {
        return false;
    }
    let path = Path::new(rel_str);
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.is_empty()
                    || s == "."
                    || s == ".."
                    || s == ".version-history"
                    || s == ".versionhistory"
                    || s.starts_with(".version-history.")
                    || s.starts_with(".versionhistory.")
                    || s == ".vcopy.json"
                    || s == ".vcopy.lock"
                    || s == ".vcopy.pid_lock"
                    || s.starts_with(".vcopy.")
                {
                    return false;
                }
                has_normal = true;
            }
            _ => return false,
        }
    }
    has_normal
}

pub fn split_stem_ext(filename: &str) -> (&str, &str) {
    if filename.starts_with('.') && !filename[1..].contains('.') {
        // e.g. ".bashrc" -> stem=".bashrc", ext=""
        return (filename, "");
    }
    match filename.rfind('.') {
        Some(idx) if idx > 0 => (&filename[..idx], &filename[idx..]),
        _ => (filename, ""),
    }
}

pub fn parse_timestamp_segment(s: &str) -> Option<u64> {
    if s.len() != 17 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'_' {
        return None;
    }
    if !b[0..4].iter().all(u8::is_ascii_digit)
        || !b[5..7].iter().all(u8::is_ascii_digit)
        || !b[8..10].iter().all(u8::is_ascii_digit)
        || !b[11..13].iter().all(u8::is_ascii_digit)
        || !b[13..15].iter().all(u8::is_ascii_digit)
        || !b[15..17].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let digits = format!(
        "{}{}{}{}{}{}",
        &s[0..4],
        &s[5..7],
        &s[8..10],
        &s[11..13],
        &s[13..15],
        &s[15..17]
    );
    digits.parse::<u64>().ok()
}

/// Parses a versioned flat filename such as "notes.v1.txt" or "notes.2026-11-12_143000.txt"
/// into the base filename ("notes.txt") and the version counter/timestamp.
/// Supports extensions, compound extensions, and extensionless files (e.g. "script.v2").
pub fn parse_version_filename(filename: &str) -> Option<(String, u64)> {
    if !is_safe_flat_filename(filename) {
        return None;
    }
    let (stem, ext) = split_stem_ext(filename);

    // Case 1: filename has extension, and stem ends with .v<N> (e.g. "notes.v1.txt")
    if let Some(v_idx) = stem.rfind(".v") {
        let version_str = &stem[v_idx + 2..];
        if !version_str.is_empty() && version_str.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(version_num) = version_str.parse::<u64>() {
                let mut base_stem = &stem[..v_idx];
                // Check if base_stem itself ends with a timestamp (e.g. "notes.2026-11-12_143000.v1.txt")
                if base_stem.len() > 18
                    && base_stem.as_bytes()[base_stem.len() - 18] == b'.'
                    && parse_timestamp_segment(&base_stem[base_stem.len() - 17..]).is_some()
                {
                    base_stem = &base_stem[..base_stem.len() - 18];
                }
                if !base_stem.is_empty() {
                    let base_name = format!("{}{}", base_stem, ext);
                    return Some((base_name, version_num));
                }
            }
        }
    }

    // Case 2: filename has no trailing extension, so split_stem_ext treated .v<N> as ext (e.g. "script.v10")
    if let Some(version_str) = ext.strip_prefix(".v") {
        if !version_str.is_empty() && version_str.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(version_num) = version_str.parse::<u64>() {
                let mut base_stem = stem;
                if base_stem.len() > 18
                    && base_stem.as_bytes()[base_stem.len() - 18] == b'.'
                    && parse_timestamp_segment(&base_stem[base_stem.len() - 17..]).is_some()
                {
                    base_stem = &base_stem[..base_stem.len() - 18];
                }
                if !base_stem.is_empty() {
                    return Some((base_stem.to_string(), version_num));
                }
            }
        }
    }

    // Case 3: filename has extension, and stem ends with .<YYYY-MM-DD_HHMMSS> (e.g. "notes.2026-11-12_143000.txt")
    if stem.len() > 18 && stem.as_bytes()[stem.len() - 18] == b'.' {
        let ts_str = &stem[stem.len() - 17..];
        if let Some(ts_val) = parse_timestamp_segment(ts_str) {
            let base_stem = &stem[..stem.len() - 18];
            if !base_stem.is_empty() {
                let base_name = format!("{}{}", base_stem, ext);
                return Some((base_name, ts_val));
            }
        }
    }

    // Case 4: extensionless file whose split_stem_ext treated .<YYYY-MM-DD_HHMMSS> as ext (e.g. "script.2026-11-12_143000")
    if let Some(ts_str) = ext.strip_prefix('.') {
        if let Some(ts_val) = parse_timestamp_segment(ts_str) {
            if !stem.is_empty() {
                return Some((stem.to_string(), ts_val));
            }
        }
    }

    None
}

pub fn is_reserved_flat_name(name: &str) -> bool {
    name == ".version-history.baseline.json"
        || name == ".version-history.manifest.jsonl"
        || name == ".version-history.lock"
        || name == ".version-history.pid_lock"
        || name == ".versionhistory.baseline.json"
        || name == ".versionhistory.manifest.jsonl"
        || name == ".versionhistory.lock"
        || name == ".versionhistory.pid_lock"
        || name.starts_with(".version-history.")
        || name.starts_with(".versionhistory.")
        || name == ".vcopy.json"
        || name == ".vcopy.lock"
        || name == ".vcopy.pid_lock"
        || name.starts_with(".vcopy.")
        // Atomic staging files are always hidden: ".<file>.tmp.<pid>.<id>". Ordinary user
        // files such as "report.tmp.2026.log" must NOT be treated as reserved, otherwise
        // flat-mode name allocation can never find a free candidate.
        || (name.starts_with('.') && name.contains(".tmp."))
}

/// Returns true if the file at `path` is a regular file whose size (and CRC32 when recorded)
/// matches `state`.
pub fn file_matches_state(path: &Path, state: &crate::models::FileState) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() != state.size {
        return false;
    }
    match state.crc32 {
        Some(expected) => compute_file_crc32(path).ok() == Some(expected),
        None => true,
    }
}

/// Validates a `--time` value: `latest`, or a (prefix of a) `YYYY-MM-DD_HHMMSS` timestamp.
pub fn validate_time_target(target: &str) -> io::Result<()> {
    if target == "latest" {
        return Ok(());
    }
    const TEMPLATE: &[u8] = b"0000-00-00_000000";
    let bytes = target.as_bytes();
    let ok = !bytes.is_empty()
        && bytes.len() <= TEMPLATE.len()
        && bytes.iter().zip(TEMPLATE).all(|(c, tpl)| {
            if *tpl == b'0' {
                c.is_ascii_digit()
            } else {
                c == tpl
            }
        });
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Invalid --time value '{}': expected 'latest' or a timestamp (or prefix) in YYYY-MM-DD_HHMMSS format, e.g. '2026-11-09' or '2026-11-09_083000'",
                target
            ),
        ))
    }
}

/// Refuses to write through a symlinked directory that sits between `root` and `target`
/// (the zero-links invariant: never follow links inside the backup destination).
pub fn ensure_no_symlinked_dirs(root: &Path, target: &Path) -> io::Result<()> {
    let Ok(rel) = target.strip_prefix(root) else {
        return Ok(());
    };
    let comps: Vec<_> = rel.components().collect();
    let mut cur = root.to_path_buf();
    for comp in comps.iter().take(comps.len().saturating_sub(1)) {
        cur.push(comp.as_os_str());
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Safety error: '{}' inside the backup destination is a symbolic link; refusing to follow links in the destination",
                        cur.display()
                    ),
                ));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    Ok(())
}

fn truncate_at_char_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn is_safe_flat_filename(name: &str) -> bool {
    !name.contains('/')
        && !name.contains('\\')
        && !is_reserved_flat_name(name)
        && is_safe_relative_path(name)
        && Path::new(name).components().count() == 1
}

pub fn resolve_clean_path(path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Path cannot be empty",
        ));
    }

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    // Walk up to find the longest existing ancestor that can be canonicalized
    let mut existing = abs.as_path();
    let mut tail_components = Vec::new();
    while !existing.exists() {
        if let Some(name) = existing.file_name() {
            tail_components.push(name.to_os_string());
        }
        match existing.parent() {
            Some(p) if !p.as_os_str().is_empty() => existing = p,
            _ => break,
        }
    }

    let mut base = if existing.exists() {
        fs::canonicalize(existing)?
    } else {
        existing.to_path_buf()
    };

    for comp in tail_components.into_iter().rev() {
        base.push(comp);
    }

    // Normalize any remaining "." or ".." in non-existent tail
    let mut normalized = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("Invalid path traversal in {}", path.display()),
                    ));
                }
            }
            Component::Normal(c) => normalized.push(c),
        }
    }

    Ok(normalized)
}

pub fn is_system_or_root_directory(path: &Path) -> bool {
    if path.parent().is_none() {
        return true;
    }
    let p_str = path.to_string_lossy();
    let stripped = p_str.strip_prefix(r"\\?\").unwrap_or(&p_str);
    let trimmed = stripped.trim_end_matches(['/', '\\']);

    let blocked_unix = [
        "/etc",
        "/private/etc",
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/var",
        "/private/var",
        "/boot",
        "/dev",
        "/sys",
        "/proc",
        "/root",
        "/System",
        "/Applications",
        "/Library",
    ];
    for b in &blocked_unix {
        if trimmed == *b {
            return true;
        }
    }

    let lower = trimmed.to_lowercase();
    lower == "c:"
        || lower == "c:\\windows"
        || lower == "c:/windows"
        || lower.starts_with("c:\\windows\\system32")
        || lower.starts_with("c:/windows/system32")
        || lower == "c:\\program files"
        || lower == "c:/program files"
        || lower == "c:\\program files (x86)"
        || lower == "c:/program files (x86)"
        || lower == "c:\\recovery"
        || lower == "c:/recovery"
}

pub fn is_user_home_directory(path: &Path) -> bool {
    let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) else {
        return false;
    };
    if home.is_empty() {
        return false;
    }
    let home_path = Path::new(&home);
    if let (Ok(clean_p), Ok(clean_home)) = (resolve_clean_path(path), resolve_clean_path(home_path))
    {
        return clean_p == clean_home;
    }
    false
}

pub fn is_foreign_populated_directory(dest: &Path) -> bool {
    if !dest.is_dir() {
        return false;
    }
    if dest.join(".version-history").is_dir()
        || dest.join(".version-history.baseline.json").is_file()
        || dest.join(".version-history.manifest.jsonl").is_file()
        || dest.join(".versionhistory.baseline.json").is_file()
        || dest.join(".versionhistory.manifest.jsonl").is_file()
        || dest.join(".vcopy.json").is_file()
    {
        return false;
    }
    if let Ok(entries) = std::fs::read_dir(dest) {
        let mut has_foreign = false;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".version-history"
                || name == ".version-history.lock"
                || name == ".version-history.pid_lock"
                || name == ".version-history.baseline.json"
                || name == ".version-history.manifest.jsonl"
                || name == ".versionhistory.baseline.json"
                || name == ".versionhistory.manifest.jsonl"
                || name == ".vcopy.json"
            {
                return false;
            }
            if !is_reserved_flat_name(&name) {
                has_foreign = true;
            }
        }
        return has_foreign;
    }
    false
}

pub fn validate_dest_path(dest: &Path, allow_existing: bool) -> io::Result<PathBuf> {
    let clean_dest = resolve_clean_path(dest)?;
    if is_system_or_root_directory(&clean_dest) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Safety error: refusing to use system or root directory '{}' as destination",
                clean_dest.display()
            ),
        ));
    }
    if is_user_home_directory(&clean_dest) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Safety error: refusing to use home directory '{}' directly as backup destination. Please use a dedicated subdirectory (e.g. '{}/backups') instead.",
                clean_dest.display(),
                clean_dest.display()
            ),
        ));
    }
    if dest.exists() && !dest.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Destination path '{}' exists and is not a directory",
                dest.display()
            ),
        ));
    }
    if clean_dest
        .components()
        .any(|c| c.as_os_str() == ".version-history")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Safety error: destination '{}' cannot be inside a .version-history directory",
                dest.display()
            ),
        ));
    }
    if !allow_existing && is_foreign_populated_directory(&clean_dest) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Safety error: destination '{}' exists and contains non-vcopy files, but has no vcopy repository metadata. To avoid accidentally adopting or displacing files in an unrelated directory, choose an empty directory or pass --allow-existing or --force.",
                clean_dest.display()
            ),
        ));
    }
    Ok(clean_dest)
}

pub fn validate_sync_paths(
    sources: &[PathBuf],
    dest: &Path,
    allow_existing: bool,
    allow_missing_source: bool,
) -> io::Result<()> {
    let clean_dest = validate_dest_path(dest, allow_existing)?;

    for src in sources {
        if src.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Source path cannot be empty",
            ));
        }
        if !allow_missing_source && !src.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "Safety error: source path '{}' does not exist or is unavailable. Aborting sync to prevent accidental deletion of destination data. (Pass --allow-missing-source or --force to proceed anyway)",
                    src.display()
                ),
            ));
        }
        let clean_src = resolve_clean_path(src)?;
        if clean_src == clean_dest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Safety error: source '{}' and destination '{}' cannot be the same path",
                    src.display(),
                    dest.display()
                ),
            ));
        }
        if clean_dest.starts_with(&clean_src) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Safety error: destination '{}' cannot be inside source '{}'",
                    dest.display(),
                    src.display()
                ),
            ));
        }
        if clean_src.starts_with(&clean_dest) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Safety error: source '{}' cannot be inside destination '{}'",
                    src.display(),
                    dest.display()
                ),
            ));
        }
    }

    Ok(())
}

pub fn validate_restore_paths(
    dest: &Path,
    target_out: &Path,
    allow_existing: bool,
) -> io::Result<()> {
    let clean_dest = validate_dest_path(dest, true)?;
    let clean_out = resolve_clean_path(target_out)?;

    if is_system_or_root_directory(&clean_out) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Safety error: refusing to use system or root directory '{}' as restore output directory",
                clean_out.display()
            ),
        ));
    }
    if is_user_home_directory(&clean_out) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Safety error: refusing to restore directly into home directory '{}'. Please use a dedicated subdirectory instead.",
                clean_out.display()
            ),
        ));
    }
    if target_out.exists() && !target_out.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Restore output path '{}' exists and is not a directory",
                target_out.display()
            ),
        ));
    }
    if clean_out == clean_dest {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Safety error: restore output '{}' cannot be the same as backup destination '{}'",
                target_out.display(),
                dest.display()
            ),
        ));
    }
    if clean_out.starts_with(&clean_dest) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Safety error: restore output '{}' cannot be inside backup destination '{}'",
                target_out.display(),
                dest.display()
            ),
        ));
    }
    if clean_dest.starts_with(&clean_out) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Safety error: backup destination '{}' cannot be inside restore output '{}'",
                dest.display(),
                target_out.display()
            ),
        ));
    }
    if !allow_existing && target_out.is_dir() {
        if let Ok(mut entries) = std::fs::read_dir(target_out) {
            if entries.next().is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Safety error: restore target '{}' is not empty. Pass --allow-existing or --force to overwrite/merge into an existing directory.",
                        target_out.display()
                    ),
                ));
            }
        }
    }

    Ok(())
}

pub fn sanitize_segment(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect()
}

pub fn get_file_metadata(path: &Path) -> std::io::Result<(u64, i64, SystemTime)> {
    let meta = fs::metadata(path)?;
    let size = meta.len();
    let mtime = meta.modified()?;
    let mtime_ns = match mtime.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i64,
        Err(e) => -(e.duration().as_nanos() as i64),
    };
    Ok((size, mtime_ns, mtime))
}

pub fn get_file_permissions(path: &Path) -> (Option<u32>, Option<bool>) {
    let Ok(meta) = fs::metadata(path) else {
        return (None, None);
    };

    let readonly = Some(meta.permissions().readonly());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = Some(meta.permissions().mode() & 0o7777);
        (mode, readonly)
    }

    #[cfg(not(unix))]
    {
        (None, readonly)
    }
}

pub fn apply_file_permissions(
    path: &Path,
    mode: Option<u32>,
    readonly: Option<bool>,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(m) = mode {
            let perms = fs::Permissions::from_mode(m);
            fs::set_permissions(path, perms)?;
        } else if let Some(ro) = readonly {
            let meta = fs::metadata(path)?;
            let mut perms = meta.permissions();
            let current_mode = perms.mode() & 0o7777;
            let new_mode = if ro {
                current_mode & !0o222
            } else {
                current_mode | 0o200
            };
            perms.set_mode(new_mode);
            fs::set_permissions(path, perms)?;
        }
    }

    #[cfg(not(unix))]
    {
        let ro_target = readonly.or_else(|| mode.map(|m| (m & 0o200) == 0));
        if let Some(ro) = ro_target {
            let meta = fs::metadata(path)?;
            let mut perms = meta.permissions();
            perms.set_readonly(ro);
            fs::set_permissions(path, perms)?;
        }
    }

    Ok(())
}

pub fn mtime_ns_to_system_time(mtime_ns: i64) -> SystemTime {
    if mtime_ns >= 0 {
        UNIX_EPOCH + Duration::from_nanos(mtime_ns as u64)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_nanos((-mtime_ns) as u64))
            .unwrap_or(UNIX_EPOCH)
    }
}

pub fn set_file_mtime(path: &Path, mtime: SystemTime) -> std::io::Result<()> {
    let file = match File::options().write(true).open(path) {
        Ok(f) => f,
        Err(_) => File::open(path)?,
    };
    let times = FileTimes::new().set_modified(mtime);
    file.set_times(times)?;
    Ok(())
}

const SMALL_COPY_BUF_SIZE: usize = 64 * 1024;
const LARGE_COPY_BUF_SIZE: usize = 1024 * 1024; // 1 MiB
const LARGE_FILE_THRESHOLD: u64 = 1024 * 1024; // 1 MiB
const PIPELINE_RING_SLOTS: usize = 3; // 3 MiB reusable heap ring
const PIPELINE_FILE_THRESHOLD: u64 = 2 * 1024 * 1024; // 2 MiB (at least 2 full blocks)
#[cfg(target_os = "linux")]
pub(crate) const FADVISE_WINDOW_BYTES: u64 = LARGE_COPY_BUF_SIZE as u64; // 1 MiB rolling DONTNEED window

// Deliberate single-writer serialization for >= 2 MiB copies: avoids HDD/USB/SMR
// multi-stream seek thrashing and bounds ring memory to one 3 MiB allocation.
static COPY_PIPELINE: OnceLock<Mutex<Option<CopyPipeline<File>>>> = OnceLock::new();

fn open_src_for_copy(src: &Path, is_large: bool) -> io::Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    if is_large {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
        opts.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
    }
    let _ = is_large;
    opts.open(src)
}

fn create_dst_for_copy(tmp_path: &Path, is_large: bool) -> io::Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(windows)]
    if is_large {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
        opts.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
    }
    let _ = is_large;
    opts.open(tmp_path)
}

#[cfg(target_os = "linux")]
fn advise_sequential_noreuse(file: &File) {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    unsafe {
        let _ = libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_SEQUENTIAL);
        let _ = libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_NOREUSE);
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn advise_dontneed(file: &File, offset: u64, len: u64) {
    if len == 0 {
        return;
    }
    if let (Ok(off), Ok(l)) = (libc::off_t::try_from(offset), libc::off_t::try_from(len)) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            let _ = libc::posix_fadvise(file.as_raw_fd(), off, l, libc::POSIX_FADV_DONTNEED);
        }
    }
}

#[cfg(target_os = "macos")]
fn advise_nocache_macos(file: &File, is_reader: bool) {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    unsafe {
        let _ = libc::fcntl(fd, libc::F_NOCACHE, 1);
        if is_reader {
            let _ = libc::fcntl(fd, libc::F_RDAHEAD, 1);
        }
    }
}

#[cfg(target_os = "linux")]
fn preallocate_file(file: &File, size: u64) -> bool {
    if size == 0 {
        return false;
    }
    if let Ok(len) = libc::off_t::try_from(size) {
        use std::os::unix::io::AsRawFd;
        // Use fallocate(2) directly rather than posix_fallocate(3): on glibc, posix_fallocate
        // falls back to manually zero-filling the entire file on filesystems without fallocate
        // support (FAT32, exFAT, FUSE), which would double writes. fallocate(2) simply returns
        // -1 (EOPNOTSUPP) with zero overhead on unsupported filesystems.
        unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, len) == 0 }
    } else {
        false
    }
}

#[cfg(windows)]
fn preallocate_file(file: &File, size: u64) -> bool {
    if size == 0 {
        return false;
    }
    file.set_len(size).is_ok()
}

#[cfg(not(any(target_os = "linux", windows)))]
fn preallocate_file(_file: &File, _size: u64) -> bool {
    false
}

fn copy_stream_large_sync(
    reader: &mut File,
    mut writer: File,
    src_size: u64,
    preallocated: bool,
) -> io::Result<(File, u64, u32)> {
    let mut buf = vec![0u8; LARGE_COPY_BUF_SIZE];
    let mut total = 0u64;
    let mut hasher = crc32fast::Hasher::new();
    #[cfg(target_os = "linux")]
    let mut dropped = 0u64;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n])?;
        total += n as u64;

        #[cfg(target_os = "linux")]
        while total - dropped >= FADVISE_WINDOW_BYTES {
            advise_dontneed(reader, dropped, FADVISE_WINDOW_BYTES);
            advise_dontneed(&writer, dropped, FADVISE_WINDOW_BYTES);
            dropped += FADVISE_WINDOW_BYTES;
        }
    }

    // If the source file shrank concurrently after preallocation, trim trailing zero bytes.
    if preallocated && total < src_size {
        writer.set_len(total)?;
    }

    #[cfg(target_os = "linux")]
    if total > dropped {
        let rem = total - dropped;
        advise_dontneed(reader, dropped, rem);
        advise_dontneed(&writer, dropped, rem);
    }

    Ok((writer, total, hasher.finalize()))
}

fn copy_stream(
    reader: &mut File,
    mut writer: File,
    src_size: u64,
    is_large: bool,
) -> io::Result<(File, u64, u32)> {
    // Tier 1 (< 1 MiB): synchronous 64 KiB stack buffer, zero heap allocs or threads.
    if !is_large {
        let mut buf = [0u8; SMALL_COPY_BUF_SIZE];
        let mut total = 0u64;
        let mut hasher = crc32fast::Hasher::new();
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            hasher.update(&buf[..n]);
            writer.write_all(&buf[..n])?;
            total += n as u64;
        }
        return Ok((writer, total, hasher.finalize()));
    }

    #[cfg(target_os = "linux")]
    {
        advise_sequential_noreuse(reader);
        advise_sequential_noreuse(&writer);
    }
    #[cfg(target_os = "macos")]
    {
        advise_nocache_macos(reader, true);
        advise_nocache_macos(&writer, false);
    }

    let preallocated = preallocate_file(&writer, src_size);

    // Tier 2 (1 MiB .. 2 MiB): synchronous 1 MiB heap buffer with full hints & preallocation.
    if src_size < PIPELINE_FILE_THRESHOLD {
        return copy_stream_large_sync(reader, writer, src_size, preallocated);
    }

    // Tier 3 (>= 2 MiB): persistent single-writer 3-slot ring-buffer pipeline.
    let mutex = COPY_PIPELINE.get_or_init(|| Mutex::new(None));
    let mut guard = match mutex.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            let mut g = poisoned.into_inner();
            *g = None;
            g
        }
    };

    if guard.as_ref().is_some_and(|p| p.is_dead()) {
        *guard = None;
    }

    if guard.is_none() {
        match CopyPipeline::try_new(LARGE_COPY_BUF_SIZE, PIPELINE_RING_SLOTS) {
            Ok(p) => *guard = Some(p),
            Err(_) => {
                // Graceful fallback if OS refuses thread creation (e.g. EAGAIN/ENOMEM).
                drop(guard);
                return copy_stream_large_sync(reader, writer, src_size, preallocated);
            }
        }
    }

    let res = guard
        .as_mut()
        .expect("pipeline initialized above")
        .copy_file_with_crc32(reader, writer, src_size, preallocated);

    if guard.as_ref().is_some_and(|p| p.is_dead()) {
        *guard = None;
    }

    res
}

pub fn copy_atomic(src: &Path, dst: &Path, pid: u32, counter: u64) -> std::io::Result<u64> {
    copy_atomic_with_crc32(src, dst, pid, counter).map(|(bytes, _)| bytes)
}

pub fn copy_atomic_with_crc32(
    src: &Path,
    dst: &Path,
    pid: u32,
    counter: u64,
) -> std::io::Result<(u64, u32)> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let orig_name = dst
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    // Keep the staging name well below the common 255-byte filename limit even for very
    // long destination names; uniqueness comes from pid + counter.
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        truncate_at_char_boundary(&orig_name, 100),
        pid,
        counter
    );
    let tmp_path = dst.with_file_name(tmp_name);

    let src_meta = fs::metadata(src).ok();
    let src_size = src_meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let is_large = src_size >= LARGE_FILE_THRESHOLD;

    // Copy via explicit userspace streaming rather than fs::copy/io::copy so that:
    // 1. Restrictive OS permissions (chmod 0444 / readonly) are not applied to backup mirror files.
    // 2. Same-filesystem copy_file_range reflinks cannot occur (preserving the zero-links invariant).
    // 3. Large files use 3-tier streaming: 64 KiB stack (< 1 MiB), 1 MiB sync (1..2 MiB), or the
    //    decoupled 3x1 MiB ring-buffer pipeline (>= 2 MiB) with preallocation and platform cache hints.
    // 4. CRC32 is streamed on the fly during the single read pass, avoiding a second disk read.
    let copy_res = (|| -> std::io::Result<(u64, u32)> {
        let mut reader = open_src_for_copy(src, is_large)?;
        let writer = create_dst_for_copy(&tmp_path, is_large)?;
        let (writer, bytes, crc32) = copy_stream(&mut reader, writer, src_size, is_large)?;
        // Preserve modified timestamp on the already-open handle before closing
        if let Some(ref meta) = src_meta {
            if let Ok(mtime) = meta.modified() {
                let _ = writer.set_times(FileTimes::new().set_modified(mtime));
            }
        }
        Ok((bytes, crc32))
    })();
    let (bytes, crc32) = match copy_res {
        Ok(res) => res,
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
    };

    if let Err(e) = fs::rename(&tmp_path, dst) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok((bytes, crc32))
}

pub fn cleanup_empty_parents(file_path: &Path, stop_at_root: &Path) {
    let mut current = file_path.parent();
    while let Some(dir) = current {
        if dir == stop_at_root || !dir.starts_with(stop_at_root) {
            break;
        }
        if dir.file_name().is_some_and(|n| n == ".version-history") {
            break;
        }
        // fs::remove_dir only removes an empty directory; stops at first non-empty ancestor
        if fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

pub fn parse_sources(
    sources_in: &[PathBuf],
    paths_from: &[String],
) -> std::io::Result<Vec<PathBuf>> {
    let mut resolved = Vec::new();

    for pf in paths_from {
        if pf == "-" {
            let stdin = io::stdin();
            let reader = stdin.lock();
            for line in reader.lines() {
                let line = line?;
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                resolved.push(PathBuf::from(trimmed));
            }
        } else if (pf.contains('*') || pf.contains('?') || pf.contains('['))
            && !Path::new(pf).exists()
        {
            let paths: Vec<PathBuf> = match glob::glob(pf) {
                Ok(entries) => entries
                    .filter_map(Result::ok)
                    .filter(|p| p.is_file())
                    .collect(),
                Err(e) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("Invalid glob pattern '{}': {}", pf, e),
                    ));
                }
            };

            if paths.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("No files matched pattern '{}'", pf),
                ));
            }

            let mut sorted_paths = paths;
            sorted_paths.sort();

            for path in sorted_paths {
                let file = File::open(&path)?;
                let reader = BufReader::new(file);
                for line in reader.lines() {
                    let line = line?;
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    resolved.push(PathBuf::from(trimmed));
                }
            }
        } else {
            let file = File::open(pf)?;
            let reader = BufReader::new(file);
            for line in reader.lines() {
                let line = line?;
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                resolved.push(PathBuf::from(trimmed));
            }
        }
    }

    for s in sources_in {
        let s_str = s.to_string_lossy();
        // An existing literal path (e.g. "Album [2020]") always wins over glob expansion,
        // otherwise "[2020]" would be treated as a character class and match other folders.
        if (s_str.contains('*') || s_str.contains('?') || s_str.contains('[')) && !s.exists() {
            if let Ok(entries) = glob::glob(&s_str) {
                let mut matched: Vec<PathBuf> = entries.filter_map(Result::ok).collect();
                matched.sort();
                if !matched.is_empty() {
                    resolved.extend(matched);
                    continue;
                }
            }
        }
        resolved.push(s.clone());
    }

    Ok(resolved)
}

pub fn build_mappings(sources: &[PathBuf], flatten: bool) -> Vec<SourceMapping> {
    if sources.len() == 1 && !flatten {
        return vec![SourceMapping {
            source_path: sources[0].to_string_lossy().to_string(),
            destination_prefix: "".to_string(),
        }];
    }

    // Count how many file sources share the same basename so colliding file sources
    // (e.g. /dir1/notes.txt and /dir2/notes.txt) get disambiguated prefixes.
    let mut file_name_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for src in sources {
        if src.is_file() {
            let fname = src
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "file".to_string());
            *file_name_counts.entry(fname).or_insert(0) += 1;
        }
    }

    let mut map = Vec::new();
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    for src in sources {
        let base_name = if src.is_file() {
            let fname = src
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "file".to_string());
            if file_name_counts.get(&fname).copied().unwrap_or(0) > 1 {
                let parent_orig = src
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|s| s.to_string_lossy().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "file_src".to_string());
                let count = counts.entry(parent_orig.clone()).or_insert(0);
                *count += 1;
                if *count > 1 {
                    format!("{}_{}", parent_orig, count)
                } else {
                    parent_orig
                }
            } else {
                "".to_string()
            }
        } else {
            let orig = src
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "source".to_string());
            let count = counts.entry(orig.clone()).or_insert(0);
            *count += 1;
            if *count > 1 {
                format!("{}_{}", orig, count)
            } else if sources.len() == 1 {
                "".to_string()
            } else {
                orig
            }
        };

        map.push(SourceMapping {
            source_path: src.to_string_lossy().to_string(),
            destination_prefix: sanitize_segment(&base_name),
        });
    }
    map
}

#[allow(clippy::manual_is_multiple_of)]
pub fn format_thousand_sep(n: u64) -> String {
    let s = n.to_string();
    let mut result = String::new();
    let len = s.len();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            result.push(',');
        }
        result.push(c);
    }
    result
}

pub fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{} B", bytes);
    }
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    let mut val = bytes as f64 / 1024.0;
    let mut unit_idx = 0;
    while val >= 1024.0 && unit_idx < UNITS.len() - 1 {
        val /= 1024.0;
        unit_idx += 1;
    }
    format!(
        "{:.1} {} ({} B)",
        val,
        UNITS[unit_idx],
        format_thousand_sep(bytes)
    )
}

#[allow(dead_code)]
pub fn format_size_compact(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{} B", bytes);
    }
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    let mut val = bytes as f64 / 1024.0;
    let mut unit_idx = 0;
    while val >= 1024.0 && unit_idx < UNITS.len() - 1 {
        val /= 1024.0;
        unit_idx += 1;
    }
    format!("{:.1} {}", val, UNITS[unit_idx])
}

/// Optimal string alignment (restricted Damerau-Levenshtein) distance.
/// Counts insertions, deletions, substitutions, and adjacent transpositions as cost 1.
pub fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let m = a_chars.len();
    let n = b_chars.len();

    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }

    let mut d = vec![vec![0usize; n + 1]; m + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }

    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            let mut best = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1
                && j > 1
                && a_chars[i - 1] == b_chars[j - 2]
                && a_chars[i - 2] == b_chars[j - 1]
            {
                best = best.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = best;
        }
    }

    d[m][n]
}

/// Return the closest matching candidate from `candidates` for `input` if within a
/// conservative typo threshold, or `None` if no candidate is sufficiently close.
pub fn suggest_closest<'a>(input: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let input_lower = input.to_ascii_lowercase();
    if input_lower.len() < 2 {
        return None;
    }

    let mut best: Option<(&'a str, usize, bool)> = None;
    for &cand in candidates {
        let cand_lower = cand.to_ascii_lowercase();
        let dist = damerau_levenshtein(&input_lower, &cand_lower);
        let max_dist = if cand_lower.len() <= 3 {
            1
        } else if cand_lower.len() <= 8 {
            2
        } else {
            3
        };
        let is_prefix = input_lower.len() >= 3 && cand_lower.starts_with(&input_lower);

        if dist <= max_dist || is_prefix {
            let replace = match best {
                None => true,
                Some((_, best_dist, best_prefix)) => {
                    dist < best_dist || (dist == best_dist && is_prefix && !best_prefix)
                }
            };
            if replace {
                best = Some((cand, dist, is_prefix));
            }
        }
    }

    best.map(|(cand, _, _)| cand)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_size() {
        assert_eq!(format_thousand_sep(0), "0");
        assert_eq!(format_thousand_sep(999), "999");
        assert_eq!(format_thousand_sep(1000), "1,000");
        assert_eq!(format_thousand_sep(12491024), "12,491,024");

        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1024), "1.0 KB (1,024 B)");
        assert_eq!(format_size(12491024), "11.9 MB (12,491,024 B)");
        assert_eq!(format_size_compact(12491024), "11.9 MB");
    }

    #[test]
    fn test_parse_version_filename() {
        assert_eq!(
            parse_version_filename("notes.v1.txt"),
            Some(("notes.txt".to_string(), 1))
        );
        assert_eq!(
            parse_version_filename("archive.tar.v3.gz"),
            Some(("archive.tar.gz".to_string(), 3))
        );
        assert_eq!(
            parse_version_filename("script.v10"),
            Some(("script".to_string(), 10))
        );
        assert_eq!(
            parse_version_filename("disambiguated_from_src.v0.json"),
            Some(("disambiguated_from_src.json".to_string(), 0))
        );
        assert_eq!(
            parse_version_filename("my.v1.file.v2.txt"),
            Some(("my.v1.file.txt".to_string(), 2))
        );

        // Date-based versions
        assert_eq!(
            parse_version_filename("notes.2026-11-12_143000.txt"),
            Some(("notes.txt".to_string(), 20261112143000))
        );
        assert_eq!(
            parse_version_filename("script.2026-11-12_143000"),
            Some(("script".to_string(), 20261112143000))
        );
        assert_eq!(
            parse_version_filename("report.2026-11-12_143000.v2.pdf"),
            Some(("report.pdf".to_string(), 2))
        );

        // Non-versioned files
        assert_eq!(parse_version_filename("notes.txt"), None);
        assert_eq!(parse_version_filename("script"), None);
        assert_eq!(parse_version_filename("video.mp4"), None);
        assert_eq!(parse_version_filename("release.v1.0.tar"), None);
        assert_eq!(parse_version_filename("notes.v.txt"), None);
        assert_eq!(parse_version_filename(".v1"), None);
        assert_eq!(
            parse_version_filename(".version-history.baseline.json"),
            None
        );
    }

    #[test]
    fn test_damerau_levenshtein_and_suggest_closest() {
        assert_eq!(damerau_levenshtein("prune", "prune"), 0);
        assert_eq!(damerau_levenshtein("prun", "prune"), 1);
        assert_eq!(damerau_levenshtein("lsit", "list"), 1);
        assert_eq!(damerau_levenshtein("maunl", "manual"), 2);

        let subcommands = [
            "auto", "create", "prune", "restore", "list", "ls", "verify", "check", "manual", "man",
        ];
        assert_eq!(suggest_closest("prun", &subcommands), Some("prune"));
        assert_eq!(suggest_closest("restor", &subcommands), Some("restore"));
        assert_eq!(suggest_closest("lsit", &subcommands), Some("list"));
        assert_eq!(suggest_closest("chek", &subcommands), Some("check"));
        assert_eq!(suggest_closest("manul", &subcommands), Some("manual"));
        assert_eq!(suggest_closest("sl", &subcommands), Some("ls"));
        assert_eq!(suggest_closest("ver", &subcommands), Some("verify"));
        assert_eq!(suggest_closest("l", &subcommands), None);
        assert_eq!(suggest_closest("my_photos", &subcommands), None);

        let flags = ["keep-daily", "keep-hourly", "dry-run", "no-defaults"];
        assert_eq!(suggest_closest("kepe-daily", &flags), Some("keep-daily"));
        assert_eq!(suggest_closest("dryrun", &flags), Some("dry-run"));
        assert_eq!(suggest_closest("no-default", &flags), Some("no-defaults"));
    }

    #[test]
    fn test_copy_atomic_small_exact_and_large_streaming() {
        let base =
            std::env::temp_dir().join(format!("vcopy_copy_atomic_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let cases: &[(&str, usize)] = &[
            ("empty.bin", 0),
            ("small.bin", 4096 + 37),
            ("exact_1m.bin", LARGE_FILE_THRESHOLD as usize),
            ("large_3m_tail.bin", 3 * 1024 * 1024 + 12_345),
        ];

        let pid = std::process::id();
        for (idx, (name, size)) in cases.iter().enumerate() {
            let src = base.join(format!("src_{}", name));
            let dst = base.join("out").join(name);

            let mut data = vec![0u8; *size];
            for (i, b) in data.iter_mut().enumerate() {
                *b = ((i.wrapping_mul(31) ^ (i >> 8)) & 0xff) as u8;
            }
            fs::write(&src, &data).unwrap();

            let expected_mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000 + idx as u64);
            set_file_mtime(&src, expected_mtime).unwrap();

            let copied = copy_atomic(&src, &dst, pid, idx as u64).unwrap();
            assert_eq!(copied, *size as u64, "byte count mismatch for {}", name);
            assert_eq!(
                compute_file_crc32(&src).unwrap(),
                compute_file_crc32(&dst).unwrap(),
                "CRC32 mismatch for {}",
                name
            );
            let dst_meta = fs::metadata(&dst).unwrap();
            assert_eq!(dst_meta.len(), *size as u64);
            let dst_mtime = dst_meta.modified().unwrap();
            assert_eq!(
                dst_mtime.duration_since(UNIX_EPOCH).unwrap().as_secs(),
                expected_mtime.duration_since(UNIX_EPOCH).unwrap().as_secs(),
                "mtime mismatch for {}",
                name
            );
        }

        // Verify no leftover .tmp staging files in output directory
        for entry in fs::read_dir(base.join("out")).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(
                !name.contains(".tmp."),
                "leftover temp file found: {}",
                name
            );
        }

        // Verify overwriting an existing destination replaces it atomically
        let overwrite_src = base.join("overwrite_src.bin");
        let overwrite_dst = base.join("out").join("large_3m_tail.bin");
        fs::write(&overwrite_src, b"smaller replacement payload").unwrap();
        let overwritten = copy_atomic(&overwrite_src, &overwrite_dst, pid, 500).unwrap();
        assert_eq!(overwritten, 27);
        assert_eq!(
            fs::read(&overwrite_dst).unwrap(),
            b"smaller replacement payload"
        );

        // Verify preallocated file is trimmed if source shrinks mid-copy
        let shrink_src = base.join("shrink_src.bin");
        let shrink_dst = base.join("out").join("shrink_dst.bin");
        let actual_data = vec![0xABu8; LARGE_FILE_THRESHOLD as usize + 500];
        fs::write(&shrink_src, &actual_data).unwrap();
        {
            let mut r = open_src_for_copy(&shrink_src, true).unwrap();
            let w = create_dst_for_copy(&shrink_dst, true).unwrap();
            // Simulate src_size being larger than actual bytes read (concurrent shrink)
            let inflated_size = actual_data.len() as u64 + 2 * 1024 * 1024;
            let (_w, written, crc) = copy_stream(&mut r, w, inflated_size, true).unwrap();
            assert_eq!(written, actual_data.len() as u64);
            assert_eq!(crc, compute_file_crc32(&shrink_src).unwrap());
        }
        assert_eq!(
            fs::metadata(&shrink_dst).unwrap().len(),
            actual_data.len() as u64,
            "preallocated file must be trimmed to actual bytes written if source shrinks"
        );

        // Verify missing source fails cleanly without leaving temp files
        let missing_src = base.join("does_not_exist.bin");
        let missing_dst = base.join("out").join("should_not_exist.bin");
        assert!(copy_atomic(&missing_src, &missing_dst, pid, 999).is_err());
        assert!(!missing_dst.exists());
        for entry in fs::read_dir(base.join("out")).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(
                !name.contains(".tmp."),
                "leftover temp file after error: {}",
                name
            );
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_copy_atomic_pipeline_threshold_boundaries() {
        let base =
            std::env::temp_dir().join(format!("vcopy_threshold_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let sizes = [
            ("below_2m.bin", PIPELINE_FILE_THRESHOLD as usize - 1),
            ("exact_2m.bin", PIPELINE_FILE_THRESHOLD as usize),
            ("above_2m.bin", PIPELINE_FILE_THRESHOLD as usize + 1),
        ];

        let pid = std::process::id();
        for (idx, (name, size)) in sizes.iter().enumerate() {
            let src = base.join(format!("src_{}", name));
            let dst = base.join("out").join(name);
            let mut data = vec![0u8; *size];
            for (i, b) in data.iter_mut().enumerate() {
                *b = ((i.wrapping_mul(17) ^ (i >> 9)) & 0xff) as u8;
            }
            fs::write(&src, &data).unwrap();

            let copied = copy_atomic(&src, &dst, pid, idx as u64).unwrap();
            assert_eq!(copied, *size as u64);
            assert_eq!(
                compute_file_crc32(&src).unwrap(),
                compute_file_crc32(&dst).unwrap(),
                "CRC32 mismatch for {}",
                name
            );
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_copy_pipeline_deterministic_concurrent_shrink() {
        use crate::copy_pipeline::PipelineSource;

        struct TruncatingSource {
            file: File,
            src_path: PathBuf,
            new_len: u64,
            chunks_read: usize,
            truncated: bool,
        }

        impl Read for TruncatingSource {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.file.read(buf)?;
                if n > 0 {
                    self.chunks_read += 1;
                    if self.chunks_read == 1 && !self.truncated {
                        // Truncate source file on disk mid-copy after chunk 1
                        let f = fs::OpenOptions::new()
                            .write(true)
                            .open(&self.src_path)
                            .unwrap();
                        f.set_len(self.new_len).unwrap();
                        self.truncated = true;
                    }
                }
                Ok(n)
            }
        }

        impl PipelineSource for TruncatingSource {
            #[cfg(target_os = "linux")]
            fn advise_dontneed(&self, offset: u64, len: u64) {
                advise_dontneed(&self.file, offset, len);
            }
        }

        let base = std::env::temp_dir().join(format!(
            "vcopy_concurrent_shrink_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let initial_size = (2 * 1024 * 1024) + (256 * 1024);
        let shrunk_size = (1024 * 1024) + 12_345;
        let mut data = vec![0u8; initial_size];
        for (i, b) in data.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(29) ^ (i >> 7)) & 0xff) as u8;
        }

        let src_path = base.join("src_shrink.bin");
        let dst_path = base.join("dst_shrink.bin");
        fs::write(&src_path, &data).unwrap();

        let mut pipeline =
            CopyPipeline::<File>::try_new(LARGE_COPY_BUF_SIZE, PIPELINE_RING_SLOTS).unwrap();
        let src_file = open_src_for_copy(&src_path, true).unwrap();
        let dst_file = create_dst_for_copy(&dst_path, true).unwrap();
        let preallocated = preallocate_file(&dst_file, initial_size as u64);

        let mut wrapper = TruncatingSource {
            file: src_file,
            src_path: src_path.clone(),
            new_len: shrunk_size as u64,
            chunks_read: 0,
            truncated: false,
        };

        let (dst_file, written) = pipeline
            .copy_file(&mut wrapper, dst_file, initial_size as u64, preallocated)
            .unwrap();
        drop(dst_file);

        assert!(wrapper.truncated);
        assert_eq!(written, shrunk_size as u64);
        assert_eq!(fs::metadata(&dst_path).unwrap().len(), shrunk_size as u64);
        assert_eq!(
            compute_file_crc32(&src_path).unwrap(),
            compute_file_crc32(&dst_path).unwrap()
        );
        assert_eq!(fs::read(&dst_path).unwrap(), &data[..shrunk_size]);

        drop(wrapper);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_copy_atomic_concurrent_threads_serialize_cleanly() {
        let base = std::env::temp_dir().join(format!(
            "vcopy_concurrent_copy_atomic_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("out")).unwrap();

        let sizes = [
            32 * 1024,
            1500 * 1024,
            2 * 1024 * 1024 + 512,
            3 * 1024 * 1024 + 4096,
        ];

        let mut handles = Vec::new();
        let pid = std::process::id();
        for (tid, &size) in sizes.iter().enumerate() {
            let src = base.join(format!("src_{}.bin", tid));
            let dst = base.join("out").join(format!("dst_{}.bin", tid));
            let mut data = vec![0u8; size];
            for (i, b) in data.iter_mut().enumerate() {
                *b = ((i.wrapping_mul(13 + tid) ^ (i >> 6)) & 0xff) as u8;
            }
            fs::write(&src, &data).unwrap();
            let expected_crc = compute_file_crc32(&src).unwrap();

            handles.push(std::thread::spawn(move || {
                let copied = copy_atomic(&src, &dst, pid, tid as u64).unwrap();
                assert_eq!(copied, size as u64);
                assert_eq!(compute_file_crc32(&dst).unwrap(), expected_crc);
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        for entry in fs::read_dir(base.join("out")).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.contains(".tmp."), "leftover temp file: {}", name);
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_copy_atomic_50_mixed_sequential_files() {
        let base = std::env::temp_dir().join(format!("vcopy_50_mixed_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("out")).unwrap();

        let pid = std::process::id();
        for idx in 0..55usize {
            let size = match idx % 3 {
                0 => (idx * 7919) % (512 * 1024),                     // Tier 1
                1 => LARGE_FILE_THRESHOLD as usize + (idx * 1024),    // Tier 2
                _ => PIPELINE_FILE_THRESHOLD as usize + (idx * 4096), // Tier 3
            };
            let src = base.join(format!("src_{}.bin", idx));
            let dst = base.join("out").join(format!("dst_{}.bin", idx));
            let mut data = vec![0u8; size];
            for (i, b) in data.iter_mut().enumerate() {
                *b = ((i.wrapping_mul(23 + (idx % 7)) ^ (i >> 8)) & 0xff) as u8;
            }
            fs::write(&src, &data).unwrap();

            let copied = copy_atomic(&src, &dst, pid, idx as u64).unwrap();
            assert_eq!(copied, size as u64);
            assert_eq!(
                compute_file_crc32(&src).unwrap(),
                compute_file_crc32(&dst).unwrap()
            );
        }

        for entry in fs::read_dir(base.join("out")).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.contains(".tmp."), "leftover temp file: {}", name);
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_compute_file_crc32_uncached_matches_cached() {
        let base =
            std::env::temp_dir().join(format!("vcopy_crc32_uncached_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let sizes = [
            0usize,
            1234,
            LARGE_FILE_THRESHOLD as usize,
            2 * 1024 * 1024 + 777,
        ];
        for (idx, &size) in sizes.iter().enumerate() {
            let path = base.join(format!("file_{}.bin", idx));
            let mut data = vec![0u8; size];
            for (i, b) in data.iter_mut().enumerate() {
                *b = ((i.wrapping_mul(31) ^ (i >> 7)) & 0xff) as u8;
            }
            fs::write(&path, &data).unwrap();

            let cached = compute_file_crc32(&path).unwrap();
            let uncached = compute_file_crc32_uncached(&path).unwrap();
            assert_eq!(cached, uncached, "CRC32 mismatch for size {}", size);
        }

        let _ = fs::remove_dir_all(&base);
    }
}
