use std::env;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const OUR_BUILD_DIR: &str = "{cargo-cache-home}/janitor/builds/{workspace-path-hash}";

#[derive(Debug)]
pub enum Error {
    Usage(String),
    Runtime(String),
}

impl Error {
    pub fn usage(msg: impl Into<String>) -> Self {
        Self::Usage(msg.into())
    }

    pub fn runtime(msg: impl Into<String>) -> Self {
        Self::Runtime(msg.into())
    }

    pub fn io(context: impl fmt::Display, err: io::Error) -> Self {
        Self::Runtime(format!("{context}: {err}"))
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => 2,
            Self::Runtime(_) => 1,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) | Self::Runtime(msg) => f.write_str(msg),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Paths {
    pub home: Option<PathBuf>,
    pub cargo_home: PathBuf,
    pub cargo_config: PathBuf,
    pub janitor_config: PathBuf,
    pub builds_root: PathBuf,
    pub index_path: PathBuf,
    pub index_stamp_path: PathBuf,
    pub log_path: PathBuf,
}

impl Paths {
    pub fn resolve() -> Result<Self, Error> {
        let home = home_dir_opt();
        let cargo_home = match env::var_os("CARGO_HOME") {
            Some(val) if !val.is_empty() => PathBuf::from(val),
            _ => home
                .as_ref()
                .ok_or_else(|| {
                    Error::runtime(
                        "could not determine CARGO_HOME (CARGO_HOME and HOME/USERPROFILE unset)",
                    )
                })?
                .join(".cargo"),
        };
        let cargo_config = cargo_home.join("config.toml");
        let janitor_config = cargo_home.join("janitor.toml");
        let janitor_dir = cargo_home.join("janitor");
        let builds_root = janitor_dir.join("builds");
        let index_path = janitor_dir.join("index.tsv");
        let index_stamp_path = janitor_dir.join("index.stamp");
        let log_path = janitor_dir.join("janitor.log");
        Ok(Self {
            home,
            cargo_home,
            cargo_config,
            janitor_config,
            builds_root,
            index_path,
            index_stamp_path,
            log_path,
        })
    }
}

pub fn home_dir_opt() -> Option<PathBuf> {
    #[cfg(windows)]
    let val = env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("HOME").filter(|v| !v.is_empty()));

    #[cfg(not(windows))]
    let val = env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("USERPROFILE").filter(|v| !v.is_empty()));

    val.map(PathBuf::from)
}

pub fn expand_tilde(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    if raw == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home.map(|h| h.join(rest));
    }
    Some(PathBuf::from(raw))
}

/// Canonicalize `path` when possible; if it does not exist, canonicalize its
/// longest existing ancestor and re-append the remaining components.
pub fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut missing = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        missing.push(name.to_os_string());
        match cur.parent() {
            Some(parent) => {
                cur = parent;
                if let Ok(mut canon) = fs::canonicalize(cur) {
                    for part in missing.into_iter().rev() {
                        canon.push(part);
                    }
                    return canon;
                }
            }
            None => break,
        }
    }
    path.to_path_buf()
}

/// Make `path` absolute without resolving symlinks (important for rustup proxies like `cargo` -> `rustup`).
pub fn make_absolute(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn path_to_slash_id(rel: &Path) -> String {
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(s) = comp {
            parts.push(s.to_string_lossy().into_owned());
        }
    }
    parts.join("/")
}

pub fn now_unix() -> u64 {
    system_time_to_unix(SystemTime::now())
}

pub fn system_time_to_unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn format_age(now: u64, then: u64) -> String {
    if then == 0 {
        return "?".to_string();
    }
    let diff = now.saturating_sub(then);
    if diff < 60 {
        format!("{diff}s ago")
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86_400)
    }
}

pub fn parse_size(raw: &str) -> Result<u64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty size value".to_string());
    }
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let num_str = s[..split].trim();
    let unit_str = s[split..].trim().to_ascii_lowercase();
    if num_str.is_empty() {
        return Err(format!("invalid size {raw:?}"));
    }

    let mult: u64 = match unit_str.as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024 * 1024 * 1024 * 1024,
        _ => return Err(format!("unknown size unit {unit_str:?} in {raw:?}")),
    };

    if num_str.contains('.') {
        let val: f64 = num_str
            .parse()
            .map_err(|_| format!("invalid size number {raw:?}"))?;
        if !val.is_finite() || val < 0.0 {
            return Err(format!("invalid size number {raw:?}"));
        }
        let bytes = val * (mult as f64);
        if !bytes.is_finite() || bytes > u64::MAX as f64 {
            return Err(format!("size overflow in {raw:?}"));
        }
        Ok(bytes.round() as u64)
    } else {
        let val: u64 = num_str
            .parse()
            .map_err(|_| format!("invalid size number {raw:?}"))?;
        val.checked_mul(mult)
            .ok_or_else(|| format!("size overflow in {raw:?}"))
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MIB {
        format!("{:.1} KiB", b / KIB)
    } else if b < GIB {
        format!("{:.1} MiB", b / MIB)
    } else if b < TIB {
        format!("{:.1} GiB", b / GIB)
    } else {
        format!("{:.1} TiB", b / TIB)
    }
}

pub fn parse_duration_secs(raw: &str) -> Result<u64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty duration value".to_string());
    }
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let num_str = s[..split].trim();
    let unit_str = s[split..].trim().to_ascii_lowercase();
    if num_str.is_empty() {
        return Err(format!("invalid duration {raw:?}"));
    }
    let val: u64 = num_str
        .parse()
        .map_err(|_| format!("invalid duration number {raw:?}"))?;
    let mult: u64 = match unit_str.as_str() {
        "" if val == 0 => 1,
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(format!("unknown duration unit {unit_str:?} in {raw:?}")),
    };
    val.checked_mul(mult)
        .ok_or_else(|| format!("duration overflow in {raw:?}"))
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn format_json_f64(v: f64) -> String {
    if !v.is_finite() {
        return "null".to_string();
    }
    let rounded = (v * 10.0).round() / 10.0;
    if (rounded.fract()).abs() < f64::EPSILON {
        format!("{}", rounded as i64)
    } else {
        format!("{rounded:.1}")
    }
}

/// Extract a top-level string field from a JSON object, handling escapes.
pub fn json_extract_top_level_string(json: &str, target_key: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let mut i = 0;

    let skip_ws = |idx: &mut usize| {
        while *idx < bytes.len() && bytes[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
    };

    skip_ws(&mut i);
    if i >= bytes.len() || bytes[i] != b'{' {
        return None;
    }
    i += 1;

    loop {
        skip_ws(&mut i);
        if i >= bytes.len() || bytes[i] == b'}' {
            return None;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        let key = parse_json_string(json, &mut i)?;
        skip_ws(&mut i);
        if i >= bytes.len() || bytes[i] != b':' {
            return None;
        }
        i += 1;
        skip_ws(&mut i);
        if i >= bytes.len() {
            return None;
        }
        if key == target_key {
            if bytes[i] == b'"' {
                return parse_json_string(json, &mut i);
            }
            return None;
        }
        skip_json_value(json, &mut i)?;
    }
}

fn parse_json_string(json: &str, idx: &mut usize) -> Option<String> {
    let bytes = json.as_bytes();
    if *idx >= bytes.len() || bytes[*idx] != b'"' {
        return None;
    }
    *idx += 1;
    let mut out = String::new();
    while *idx < bytes.len() {
        let b = bytes[*idx];
        if b == b'"' {
            *idx += 1;
            return Some(out);
        }
        if b == b'\\' {
            *idx += 1;
            if *idx >= bytes.len() {
                return None;
            }
            match bytes[*idx] {
                b'"' => {
                    out.push('"');
                    *idx += 1;
                }
                b'\\' => {
                    out.push('\\');
                    *idx += 1;
                }
                b'/' => {
                    out.push('/');
                    *idx += 1;
                }
                b'b' => {
                    out.push('\u{08}');
                    *idx += 1;
                }
                b'f' => {
                    out.push('\u{0C}');
                    *idx += 1;
                }
                b'n' => {
                    out.push('\n');
                    *idx += 1;
                }
                b'r' => {
                    out.push('\r');
                    *idx += 1;
                }
                b't' => {
                    out.push('\t');
                    *idx += 1;
                }
                b'u' => {
                    *idx += 1;
                    let code = parse_hex4(json, idx)?;
                    if (0xD800..=0xDBFF).contains(&code) {
                        if *idx + 6 <= bytes.len()
                            && bytes[*idx] == b'\\'
                            && bytes[*idx + 1] == b'u'
                        {
                            *idx += 2;
                            let low = parse_hex4(json, idx)?;
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let combined = 0x10000
                                    + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                if let Some(ch) = char::from_u32(combined) {
                                    out.push(ch);
                                    continue;
                                }
                            }
                        }
                        out.push(char::REPLACEMENT_CHARACTER);
                    } else if let Some(ch) = char::from_u32(code as u32) {
                        out.push(ch);
                    } else {
                        out.push(char::REPLACEMENT_CHARACTER);
                    }
                }
                _ => {
                    let ch = json[*idx..].chars().next()?;
                    out.push(ch);
                    *idx += ch.len_utf8();
                }
            }
        } else {
            let ch = json[*idx..].chars().next()?;
            out.push(ch);
            *idx += ch.len_utf8();
        }
    }
    None
}

fn parse_hex4(json: &str, idx: &mut usize) -> Option<u16> {
    if *idx + 4 > json.len() {
        return None;
    }
    let hex = json.get(*idx..*idx + 4)?;
    let val = u16::from_str_radix(hex, 16).ok()?;
    *idx += 4;
    Some(val)
}

fn skip_json_value(json: &str, idx: &mut usize) -> Option<()> {
    let bytes = json.as_bytes();
    while *idx < bytes.len() && bytes[*idx].is_ascii_whitespace() {
        *idx += 1;
    }
    if *idx >= bytes.len() {
        return None;
    }
    match bytes[*idx] {
        b'"' => {
            parse_json_string(json, idx)?;
            Some(())
        }
        b'{' | b'[' => {
            let mut depth = 0usize;
            while *idx < bytes.len() {
                match bytes[*idx] {
                    b'"' => {
                        parse_json_string(json, idx)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth = depth.saturating_sub(1);
                        *idx += 1;
                        if depth == 0 {
                            return Some(());
                        }
                        continue;
                    }
                    _ => {}
                }
                *idx += 1;
            }
            None
        }
        _ => {
            while *idx < bytes.len()
                && !matches!(
                    bytes[*idx],
                    b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'
                )
            {
                *idx += 1;
            }
            Some(())
        }
    }
}

pub fn free_disk_percent(builds_root: &Path) -> Option<f64> {
    if let Ok(raw) = env::var("CARGO_JANITOR_FREE_PERCENT") {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && let Ok(val) = trimmed.parse::<f64>()
            && val.is_finite()
            && val >= 0.0
        {
            return Some(val);
        }
    }

    #[cfg(unix)]
    {
        unix_df_free_percent(builds_root)
    }

    #[cfg(not(unix))]
    {
        let _ = builds_root;
        None
    }
}

#[cfg(unix)]
fn unix_df_free_percent(path: &Path) -> Option<f64> {
    let mut probe = path;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    let output = std::process::Command::new("df")
        .arg("-Pk")
        .arg(probe)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_df_pk_free_percent(&stdout)
}

#[cfg(any(unix, test))]
pub fn parse_df_pk_free_percent(output: &str) -> Option<f64> {
    let line = output.lines().rev().find(|l| !l.trim().is_empty())?;
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let cap_idx = tokens.iter().position(|t| t.ends_with('%'))?;
    if cap_idx < 3 {
        return None;
    }
    let total: u64 = tokens[cap_idx - 3].parse().ok()?;
    let avail: u64 = tokens[cap_idx - 1].parse().ok()?;
    if total == 0 {
        return None;
    }
    Some((avail as f64 / total as f64) * 100.0)
}

pub fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        if let Some(found) = executable_in_dir(&dir, name) {
            return Some(found);
        }
    }
    None
}

#[cfg(unix)]
pub fn executable_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let candidate = dir.join(name);
    let meta = fs::metadata(&candidate).ok()?;
    if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
        Some(candidate)
    } else {
        None
    }
}

#[cfg(windows)]
pub fn executable_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    for suffix in [".exe", ".cmd", ".bat", ""] {
        let candidate = dir.join(format!("{name}{suffix}"));
        if fs::metadata(&candidate).is_ok_and(|m| m.is_file()) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(all(not(unix), not(windows)))]
pub fn executable_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let candidate = dir.join(name);
    fs::metadata(&candidate)
        .is_ok_and(|m| m.is_file())
        .then_some(candidate)
}

/// Sum the sizes of all regular files inside `dir`, without following symlinks.
pub fn dir_regular_file_size(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file()
                && let Ok(meta) = fs::symlink_metadata(entry.path())
            {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn verify_target_inside_builds_root(builds_root: &Path, target: &Path) -> Result<PathBuf, Error> {
    let canon_root = fs::canonicalize(builds_root)
        .map_err(|e| Error::io(format!("canonicalizing {}", builds_root.display()), e))?;

    let target_meta = fs::symlink_metadata(target)
        .map_err(|e| Error::io(format!("reading metadata for {}", target.display()), e))?;
    if target_meta.file_type().is_symlink() {
        return Err(Error::runtime(format!(
            "refusing to delete symlink: {}",
            target.display()
        )));
    }
    if !target_meta.is_dir() {
        return Err(Error::runtime(format!(
            "refusing to delete non-directory: {}",
            target.display()
        )));
    }

    let canon_target = fs::canonicalize(target)
        .map_err(|e| Error::io(format!("canonicalizing {}", target.display()), e))?;
    if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
        return Err(Error::runtime(format!(
            "refusing to delete path outside builds root: {}",
            target.display()
        )));
    }
    Ok(canon_target)
}

/// Return false (and warn on stderr) if `path` or its immediate parent directory is a symlink.
pub fn check_safe_janitor_file_write(path: &Path) -> bool {
    if let Some(parent) = path.parent()
        && fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink())
    {
        eprintln!(
            "cargo-janitor: warning: {} is a symlink; skipping write to {}",
            parent.display(),
            path.display()
        );
        return false;
    }
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        eprintln!(
            "cargo-janitor: warning: {} is a symlink; skipping write",
            path.display()
        );
        return false;
    }
    true
}

/// Recursively remove `target`, refusing to leave `builds_root` or follow symlinks.
/// Adds the byte size of each deleted regular file to `freed`.
pub fn safe_remove_dir_all(
    builds_root: &Path,
    target: &Path,
    freed: &mut u64,
) -> Result<(), Error> {
    let canon_target = verify_target_inside_builds_root(builds_root, target)?;
    remove_tree_no_symlinks(&canon_target, freed)
}

/// Remove all files/dirs inside a build unit EXCEPT `CACHEDIR.TAG` and lock files
/// (`.cargo-build-lock` / `.cargo-lock` at unit root or depth-1 profile subdirs).
/// Profile subdirs that hold a preserved lock file are kept; empty non-lock subdirs are removed.
/// Adds the byte size of each deleted regular file to `freed`.
pub fn safe_clean_unit_keep_skeleton(
    builds_root: &Path,
    unit_dir: &Path,
    freed: &mut u64,
) -> Result<(), Error> {
    let canon_unit = verify_target_inside_builds_root(builds_root, unit_dir)?;
    clean_unit_phase1(&canon_unit, freed)
}

/// Delete the remaining skeleton (lock files, profile dirs, `CACHEDIR.TAG` LAST, and `unit_dir`).
/// Caller must run `safe_clean_unit_keep_skeleton` first so tag & lock files are deleted last.
/// Adds the byte size of each deleted regular file to `freed`.
pub fn safe_finish_remove_unit_skeleton(
    builds_root: &Path,
    unit_dir: &Path,
    freed: &mut u64,
) -> Result<(), Error> {
    let canon_unit = verify_target_inside_builds_root(builds_root, unit_dir)?;

    let entries = read_dir_resilient(&canon_unit)?;
    let Some(entries) = entries else {
        return Ok(());
    };

    let mut tag_path: Option<PathBuf> = None;
    let mut other_entries: Vec<PathBuf> = Vec::new();

    for entry in entries {
        let entry = entry.map_err(|e| Error::io(format!("reading {}", canon_unit.display()), e))?;
        let path = entry.path();
        if entry.file_name() == "CACHEDIR.TAG" {
            tag_path = Some(path);
        } else {
            other_entries.push(path);
        }
    }

    // Remove profile dirs / lock files before CACHEDIR.TAG.
    for path in other_entries {
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(Error::io(
                    format!("reading metadata for {}", path.display()),
                    e,
                ));
            }
        };
        if meta.file_type().is_symlink() {
            remove_symlink_resilient(&path)?;
        } else if meta.is_dir() {
            remove_tree_no_symlinks(&path, freed)?;
        } else {
            remove_file_resilient(&path, freed)?;
        }
    }

    // Delete CACHEDIR.TAG LAST so any earlier error leaves the unit visible.
    if let Some(tag) = tag_path {
        remove_file_resilient(&tag, freed)?;
    }

    remove_dir_resilient(&canon_unit)
}

/// Remove an empty parent bucket directory `<builds_root>/<xx>` if empty and safely inside `builds_root`.
pub fn remove_empty_bucket_dir(builds_root: &Path, unit_dir: &Path) {
    let Some(parent) = unit_dir.parent() else {
        return;
    };
    let Ok(canon_root) = fs::canonicalize(builds_root) else {
        return;
    };
    let Ok(meta) = fs::symlink_metadata(parent) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    let Ok(canon_parent) = fs::canonicalize(parent) else {
        return;
    };
    if canon_parent != canon_root && canon_parent.starts_with(&canon_root) {
        let _ = fs::remove_dir(&canon_parent);
    }
}

fn is_lock_file_name(name: &std::ffi::OsStr) -> bool {
    name == ".cargo-build-lock" || name == ".cargo-lock"
}

fn clean_unit_phase1(unit_dir: &Path, freed: &mut u64) -> Result<(), Error> {
    let Some(entries) = read_dir_resilient(unit_dir)? else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(format!("reading {}", unit_dir.display()), e))?;
        let name = entry.file_name();
        let path = entry.path();
        let ft = entry
            .file_type()
            .map_err(|e| Error::io(format!("reading file type of {}", path.display()), e))?;

        if ft.is_symlink() {
            remove_symlink_resilient(&path)?;
        } else if ft.is_file() {
            if name == "CACHEDIR.TAG" || is_lock_file_name(&name) {
                continue;
            }
            remove_file_resilient(&path, freed)?;
        } else if ft.is_dir() {
            clean_profile_dir_keep_locks(&path, freed)?;
        } else {
            remove_file_resilient(&path, freed)?;
        }
    }
    Ok(())
}

fn clean_profile_dir_keep_locks(profile_dir: &Path, freed: &mut u64) -> Result<(), Error> {
    let Some(entries) = read_dir_resilient(profile_dir)? else {
        return Ok(());
    };
    let mut kept_lock = false;
    for entry in entries {
        let entry =
            entry.map_err(|e| Error::io(format!("reading {}", profile_dir.display()), e))?;
        let name = entry.file_name();
        let path = entry.path();
        let ft = entry
            .file_type()
            .map_err(|e| Error::io(format!("reading file type of {}", path.display()), e))?;

        if ft.is_symlink() {
            remove_symlink_resilient(&path)?;
        } else if ft.is_file() {
            if is_lock_file_name(&name) {
                kept_lock = true;
                continue;
            }
            remove_file_resilient(&path, freed)?;
        } else if ft.is_dir() {
            remove_tree_no_symlinks(&path, freed)?;
        } else {
            remove_file_resilient(&path, freed)?;
        }
    }
    if !kept_lock {
        remove_dir_resilient(profile_dir)?;
    }
    Ok(())
}

fn read_dir_resilient(dir: &Path) -> Result<Option<fs::ReadDir>, Error> {
    // Re-check symlink_metadata right before read_dir; skip if it became a symlink.
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Error::io(
                format!("reading metadata for {}", dir.display()),
                e,
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(None);
    }

    match fs::read_dir(dir) {
        Ok(rd) => Ok(Some(rd)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            if try_make_owner_writable(dir) {
                // Re-verify still not a symlink after chmod.
                if fs::symlink_metadata(dir)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                {
                    return match fs::read_dir(dir) {
                        Ok(rd) => Ok(Some(rd)),
                        Err(e2) if e2.kind() == io::ErrorKind::NotFound => Ok(None),
                        Err(e2) => Err(Error::io(format!("reading {}", dir.display()), e2)),
                    };
                }
                return Ok(None);
            }
            Err(Error::io(format!("reading {}", dir.display()), e))
        }
        Err(e) => Err(Error::io(format!("reading {}", dir.display()), e)),
    }
}

fn remove_tree_no_symlinks(dir: &Path, freed: &mut u64) -> Result<(), Error> {
    let Some(entries) = read_dir_resilient(dir)? else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(format!("reading {}", dir.display()), e))?;
        let path = entry.path();
        let ft = entry
            .file_type()
            .map_err(|e| Error::io(format!("reading file type of {}", path.display()), e))?;
        if ft.is_symlink() {
            remove_symlink_resilient(&path)?;
        } else if ft.is_dir() {
            remove_tree_no_symlinks(&path, freed)?;
        } else {
            remove_file_resilient(&path, freed)?;
        }
    }
    remove_dir_resilient(dir)
}

fn remove_file_resilient(path: &Path, freed: &mut u64) -> Result<(), Error> {
    let file_size = fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map_or(0, |m| m.len());
    match fs::remove_file(path) {
        Ok(()) => {
            *freed = freed.saturating_add(file_size);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let mut retried = false;
            if let Some(parent) = path.parent() {
                retried |= try_make_owner_writable(parent);
            }
            retried |= try_make_owner_writable(path);
            if retried {
                match fs::remove_file(path) {
                    Ok(()) => {
                        *freed = freed.saturating_add(file_size);
                        return Ok(());
                    }
                    Err(e2) if e2.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(e2) => return Err(Error::io(format!("removing {}", path.display()), e2)),
                }
            }
            Err(Error::io(format!("removing {}", path.display()), e))
        }
        Err(e) => Err(Error::io(format!("removing {}", path.display()), e)),
    }
}

fn remove_dir_resilient(dir: &Path) -> Result<(), Error> {
    match fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let mut retried = false;
            if let Some(parent) = dir.parent() {
                retried |= try_make_owner_writable(parent);
            }
            retried |= try_make_owner_writable(dir);
            if retried {
                match fs::remove_dir(dir) {
                    Ok(()) => return Ok(()),
                    Err(e2) if e2.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(e2) => return Err(Error::io(format!("removing {}", dir.display()), e2)),
                }
            }
            Err(Error::io(format!("removing {}", dir.display()), e))
        }
        Err(e) => Err(Error::io(format!("removing {}", dir.display()), e)),
    }
}

fn remove_symlink_resilient(path: &Path) -> Result<(), Error> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            if let Some(parent) = path.parent()
                && try_make_owner_writable(parent)
            {
                match fs::remove_file(path) {
                    Ok(()) => return Ok(()),
                    Err(e2) if e2.kind() == io::ErrorKind::NotFound => return Ok(()),
                    #[cfg(windows)]
                    Err(_) => {
                        return fs::remove_dir(path)
                            .map_err(|e2| Error::io(format!("removing {}", path.display()), e2));
                    }
                    #[cfg(not(windows))]
                    Err(e2) => return Err(Error::io(format!("removing {}", path.display()), e2)),
                }
            }
            Err(Error::io(format!("removing {}", path.display()), e))
        }
        #[cfg(windows)]
        Err(_) => {
            fs::remove_dir(path).map_err(|e| Error::io(format!("removing {}", path.display()), e))
        }
        #[cfg(not(windows))]
        Err(e) => Err(Error::io(format!("removing {}", path.display()), e)),
    }
}

fn try_make_owner_writable(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = meta.permissions();
        let mode = perms.mode();
        let new_mode = if meta.is_dir() {
            mode | 0o700
        } else {
            mode | 0o200
        };
        if new_mode == mode {
            return false;
        }
        perms.set_mode(new_mode);
        fs::set_permissions(path, perms).is_ok()
    }
    #[cfg(not(unix))]
    {
        let mut perms = meta.permissions();
        if !perms.readonly() {
            return false;
        }
        perms.set_readonly(false);
        fs::set_permissions(path, perms).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_size_variants() {
        assert_eq!(parse_size("0").unwrap(), 0);
        assert_eq!(parse_size("1024").unwrap(), 1024);
        assert_eq!(parse_size("500B").unwrap(), 500);
        assert_eq!(parse_size("1KiB").unwrap(), 1024);
        assert_eq!(parse_size("1K").unwrap(), 1024);
        assert_eq!(parse_size("1KB").unwrap(), 1024);
        assert_eq!(parse_size("5MiB").unwrap(), 5 * 1024 * 1024);
        assert_eq!(parse_size("50GiB").unwrap(), 50 * 1024 * 1024 * 1024);
        assert_eq!(parse_size("1.5KiB").unwrap(), 1536);
        assert!(parse_size("10XB").is_err());
        assert!(parse_size("").is_err());
    }

    #[test]
    fn parse_duration_variants() {
        assert_eq!(parse_duration_secs("30s").unwrap(), 30);
        assert_eq!(parse_duration_secs("90m").unwrap(), 90 * 60);
        assert_eq!(parse_duration_secs("1h").unwrap(), 3600);
        assert_eq!(parse_duration_secs("7d").unwrap(), 7 * 86_400);
        assert_eq!(parse_duration_secs("0").unwrap(), 0);
        assert!(parse_duration_secs("7w").is_err());
        assert!(parse_duration_secs("abc").is_err());
    }

    #[test]
    fn json_extraction_and_unescaping() {
        let sample = r#"{
            "packages": [{"workspace_root": "/wrong", "name": "a"}],
            "build_directory": "/tmp/foo\/bar\\baz\"qux\u0020end",
            "workspace_root": "/home/user/proj",
            "version": 1
        }"#;
        assert_eq!(
            json_extract_top_level_string(sample, "build_directory").as_deref(),
            Some("/tmp/foo/bar\\baz\"qux end")
        );
        assert_eq!(
            json_extract_top_level_string(sample, "workspace_root").as_deref(),
            Some("/home/user/proj")
        );
        assert_eq!(json_extract_top_level_string(sample, "version"), None);
    }

    #[test]
    fn parse_df_output() {
        let sample = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n\
                      /dev/sda1        100000000  40000000  50000000      45% /\n";
        let pct = parse_df_pk_free_percent(sample).unwrap();
        assert!((pct - 50.0).abs() < 0.01);
    }

    #[test]
    fn tilde_expansion() {
        let home = Path::new("/home/alice");
        assert_eq!(
            expand_tilde("~", Some(home)),
            Some(PathBuf::from("/home/alice"))
        );
        assert_eq!(
            expand_tilde("~/code", Some(home)),
            Some(PathBuf::from("/home/alice/code"))
        );
        assert_eq!(
            expand_tilde("/opt/ws", Some(home)),
            Some(PathBuf::from("/opt/ws"))
        );
        assert_eq!(expand_tilde("~", None), None);
        assert_eq!(
            expand_tilde("/opt/ws", None),
            Some(PathBuf::from("/opt/ws"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn safe_delete_recovers_from_readonly_dir_and_file() {
        use std::os::unix::fs::PermissionsExt;

        let base = env::temp_dir().join(format!("cj-ut-ro-{}-{}", std::process::id(), now_unix()));
        let builds = base.join("builds");
        let unit = builds.join("aa").join("readonlyunit");
        let sub = unit.join("debug").join("deps");
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            unit.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(unit.join("debug").join(".cargo-build-lock"), "").unwrap();
        let ro_file = sub.join("locked.rlib");
        fs::write(&ro_file, b"hello").unwrap();

        fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).unwrap();

        let mut freed = 0u64;
        safe_clean_unit_keep_skeleton(&builds, &unit, &mut freed).unwrap();
        assert_eq!(freed, 5);
        assert!(!sub.exists(), "readonly subdir should be deleted");
        assert!(
            unit.join("CACHEDIR.TAG").exists(),
            "tag preserved in phase 1"
        );
        assert!(
            unit.join("debug").join(".cargo-build-lock").exists(),
            "lock preserved in phase 1"
        );

        safe_finish_remove_unit_skeleton(&builds, &unit, &mut freed).unwrap();
        assert_eq!(freed, 5 + 43);
        assert!(!unit.exists(), "unit fully removed in phase 2");

        let _ = fs::remove_dir_all(&base);
    }
}
