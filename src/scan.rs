use std::env;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{BuildDirStatus, JanitorConfig, check_cargo_build_dir, sccache_cache_dir};
use crate::service;
use crate::util::{
    Error, Paths, check_safe_janitor_file_write, dir_regular_file_size, format_age, format_bytes,
    format_json_f64, free_disk_percent, json_escape, json_extract_top_level_string, normalize_path,
    now_unix, path_to_slash_id, system_time_to_unix,
};

const INDEX_REFRESH_INTERVAL_SECS: u64 = 3600;
const CARGO_METADATA_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct IndexEntry {
    pub build_dir: PathBuf,
    pub workspace_root: PathBuf,
    pub last_seen_unix: u64,
}

#[derive(Debug, Default)]
pub struct Index {
    pub entries: Vec<IndexEntry>,
}

impl Index {
    pub fn load(path: &Path) -> Self {
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut entries = Vec::new();
        for line in content.lines() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split('\t');
            let (Some(bd), Some(ws), Some(ts)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            if parts.next().is_some() || bd.is_empty() || ws.is_empty() {
                continue;
            }
            let last_seen_unix = ts.parse::<u64>().unwrap_or(0);
            entries.push(IndexEntry {
                build_dir: PathBuf::from(bd),
                workspace_root: PathBuf::from(ws),
                last_seen_unix,
            });
        }
        Self { entries }
    }

    pub fn save(&self, path: &Path) -> Result<(), Error> {
        if !check_safe_janitor_file_write(path) {
            return Ok(());
        }
        if self.entries.is_empty() && !path.exists() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| Error::io(format!("creating {}", parent.display()), e))?;
        }
        let mut out = String::new();
        for entry in &self.entries {
            let bd = entry
                .build_dir
                .to_string_lossy()
                .replace(['\t', '\n', '\r'], " ");
            let ws = entry
                .workspace_root
                .to_string_lossy()
                .replace(['\t', '\n', '\r'], " ");
            out.push_str(&format!("{bd}\t{ws}\t{}\n", entry.last_seen_unix));
        }
        fs::write(path, out).map_err(|e| Error::io(format!("writing {}", path.display()), e))
    }

    /// Prune entries whose build dir AND workspace root both no longer exist.
    pub fn prune(&mut self) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|e| e.build_dir.exists() || e.workspace_root.exists());
        self.entries.len() != before
    }

    pub fn upsert(&mut self, build_dir: PathBuf, workspace_root: PathBuf, now: u64) {
        let norm_new = normalize_path(&build_dir);
        for existing in &mut self.entries {
            if existing.build_dir == build_dir || normalize_path(&existing.build_dir) == norm_new {
                existing.build_dir = build_dir;
                existing.workspace_root = workspace_root;
                existing.last_seen_unix = now;
                return;
            }
        }
        self.entries.push(IndexEntry {
            build_dir,
            workspace_root,
            last_seen_unix: now,
        });
    }

    pub fn owner_of(&self, unit_path: &Path) -> Option<PathBuf> {
        let norm_unit = normalize_path(unit_path);
        for entry in &self.entries {
            if entry.build_dir == unit_path || normalize_path(&entry.build_dir) == norm_unit {
                return Some(entry.workspace_root.clone());
            }
        }
        None
    }

    pub fn refresh(paths: &Paths, config: &JanitorConfig, now: u64, force_refresh: bool) -> Self {
        let mut index = Self::load(&paths.index_path);

        if !force_refresh && is_index_stamp_fresh(&paths.index_stamp_path, now) {
            if index.prune() {
                let _ = index.save(&paths.index_path);
            }
            return index;
        }

        let norm_cargo_home = normalize_path(&paths.cargo_home);
        let cargo_bin = env::var_os("CARGO")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "cargo".into());

        let mut candidates = Vec::new();
        for root in &config.scan_roots {
            collect_workspace_candidates(
                root,
                0,
                config.scan_depth,
                &norm_cargo_home,
                &mut candidates,
            );
        }

        for dir in candidates {
            match query_cargo_metadata(&cargo_bin, &dir, CARGO_METADATA_TIMEOUT) {
                MetadataResult::Found(build_dir, ws_root) => {
                    index.upsert(build_dir, ws_root, now);
                }
                MetadataResult::SpawnError(err) => {
                    eprintln!(
                        "cargo-janitor: warning: owner discovery skipped: cannot run cargo ({err})"
                    );
                    break;
                }
                MetadataResult::Failed => {}
            }
        }

        index.prune();
        let _ = index.save(&paths.index_path);
        write_index_stamp(&paths.index_stamp_path, now);
        index
    }
}

fn is_index_stamp_fresh(stamp_path: &Path, now: u64) -> bool {
    let Ok(raw) = fs::read_to_string(stamp_path) else {
        return false;
    };
    let Ok(ts) = raw.trim().parse::<u64>() else {
        return false;
    };
    now.saturating_sub(ts) < INDEX_REFRESH_INTERVAL_SECS
}

fn write_index_stamp(stamp_path: &Path, now: u64) {
    if !check_safe_janitor_file_write(stamp_path) {
        return;
    }
    let Some(parent) = stamp_path.parent() else {
        return;
    };
    if !parent.exists() && fs::create_dir_all(parent).is_err() {
        return;
    }
    let _ = fs::write(stamp_path, format!("{now}\n"));
}

fn collect_workspace_candidates(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    norm_cargo_home: &Path,
    out: &mut Vec<PathBuf>,
) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    if normalize_path(dir) == norm_cargo_home {
        return;
    }

    let manifest = dir.join("Cargo.toml");
    if fs::symlink_metadata(&manifest).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file()) {
        out.push(dir.to_path_buf());
        return;
    }

    if depth >= max_depth {
        return;
    }

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') || name_str == "target" || name_str == "node_modules" {
            continue;
        }
        collect_workspace_candidates(&entry.path(), depth + 1, max_depth, norm_cargo_home, out);
    }
}

enum MetadataResult {
    Found(PathBuf, PathBuf),
    SpawnError(io::Error),
    Failed,
}

fn query_cargo_metadata(
    cargo_bin: &std::ffi::OsStr,
    dir: &Path,
    timeout: Duration,
) -> MetadataResult {
    let mut child = match Command::new(cargo_bin)
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--offline",
        ])
        .current_dir(dir)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return MetadataResult::SpawnError(e),
    };

    let reader = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let stdout_bytes = reader.and_then(|h| h.join().ok()).unwrap_or_default();

    let Some(st) = status else {
        return MetadataResult::Failed;
    };
    if !st.success() {
        return MetadataResult::Failed;
    }

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let Some(build_dir) = json_extract_top_level_string(&stdout, "build_directory") else {
        return MetadataResult::Failed;
    };
    let Some(ws_root) = json_extract_top_level_string(&stdout, "workspace_root") else {
        return MetadataResult::Failed;
    };
    if build_dir.is_empty() || ws_root.is_empty() {
        return MetadataResult::Failed;
    }
    MetadataResult::Found(PathBuf::from(build_dir), PathBuf::from(ws_root))
}

#[derive(Debug)]
pub struct UnitLocks {
    _files: Vec<File>,
}

fn collect_lock_files(unit_dir: &Path) -> Vec<PathBuf> {
    let mut locks = Vec::new();
    for name in [".cargo-build-lock", ".cargo-lock"] {
        let p = unit_dir.join(name);
        if fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file()) {
            locks.push(p);
        }
    }
    if let Ok(entries) = fs::read_dir(unit_dir) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let sub = entry.path();
            for name in [".cargo-build-lock", ".cargo-lock"] {
                let p = sub.join(name);
                if fs::symlink_metadata(&p)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
                {
                    locks.push(p);
                }
            }
        }
    }
    locks
}

/// Try to acquire exclusive non-blocking locks on every lock file in `unit_dir`.
/// Returns `None` if any lock is held (unit is busy) or cannot be verified.
pub fn try_lock_unit(unit_dir: &Path) -> Option<UnitLocks> {
    let paths = collect_lock_files(unit_dir);
    let mut files = Vec::with_capacity(paths.len());
    for p in paths {
        let file = match File::options().read(true).write(true).open(&p) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                #[cfg(unix)]
                match File::open(&p) {
                    Ok(f) => f,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => return None,
                }
                #[cfg(not(unix))]
                return None;
            }
        };
        if file.try_lock().is_err() {
            return None;
        }
        files.push(file);
    }
    Some(UnitLocks { _files: files })
}

pub fn is_unit_busy(unit_dir: &Path) -> bool {
    try_lock_unit(unit_dir).is_none()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitState {
    Busy,
    Orphan,
    Empty,
    Idle,
    Ok,
}

impl UnitState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Orphan => "orphan",
            Self::Empty => "empty",
            Self::Idle => "idle",
            Self::Ok => "ok",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BuildUnit {
    pub id: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub last_used_unix: u64,
    pub busy: bool,
    pub is_skeleton: bool,
    pub owner: Option<PathBuf>,
    pub state: UnitState,
}

impl BuildUnit {
    pub fn is_orphan(&self) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|ws| !ws.join("Cargo.toml").is_file())
    }
}

pub fn scan_units(
    builds_root: &Path,
    index: &Index,
    config: &JanitorConfig,
    now: u64,
) -> Result<Vec<BuildUnit>, Error> {
    if let Some(janitor_dir) = builds_root.parent()
        && let Ok(meta) = fs::symlink_metadata(janitor_dir)
        && meta.file_type().is_symlink()
    {
        eprintln!(
            "cargo-janitor: warning: {} is a symlink; skipping builds scan for safety",
            janitor_dir.display()
        );
        return Ok(Vec::new());
    }

    let meta = match fs::symlink_metadata(builds_root) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(Error::io(
                format!("reading builds root {}", builds_root.display()),
                e,
            ));
        }
    };
    if meta.file_type().is_symlink() {
        eprintln!(
            "cargo-janitor: warning: {} is a symlink; skipping builds scan for safety",
            builds_root.display()
        );
        return Ok(Vec::new());
    }
    if !meta.is_dir() {
        return Err(Error::runtime(format!(
            "builds root {} is not a directory",
            builds_root.display()
        )));
    }

    // Verify we can read the builds root itself before walking.
    fs::read_dir(builds_root)
        .map_err(|e| Error::io(format!("reading builds root {}", builds_root.display()), e))?;

    let mut unit_dirs = Vec::new();
    find_unit_dirs(builds_root, 0, 4, &mut unit_dirs);

    let mut units = Vec::with_capacity(unit_dirs.len());
    for dir in unit_dirs {
        let rel = dir.strip_prefix(builds_root).unwrap_or(&dir);
        let id = path_to_slash_id(rel);
        let (bytes, last_used_unix, is_skeleton) = measure_unit(&dir);
        let busy = is_unit_busy(&dir);
        let owner = index.owner_of(&dir);
        let is_orphan = owner
            .as_ref()
            .is_some_and(|ws| !ws.join("Cargo.toml").is_file());
        let state = if busy {
            UnitState::Busy
        } else if is_orphan {
            UnitState::Orphan
        } else if is_skeleton {
            UnitState::Empty
        } else if now.saturating_sub(last_used_unix) > config.incremental_idle_secs {
            UnitState::Idle
        } else {
            UnitState::Ok
        };
        units.push(BuildUnit {
            id,
            path: dir,
            bytes,
            last_used_unix,
            busy,
            is_skeleton,
            owner,
            state,
        });
    }
    Ok(units)
}

pub fn has_cachedir_tag(dir: &Path) -> bool {
    let tag = dir.join("CACHEDIR.TAG");
    fs::symlink_metadata(&tag).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
}

/// True if `dir` has a direct non-symlink child dir `<profile>` containing a
/// non-symlink regular file `.cargo-build-lock`.
pub fn has_profile_build_lock(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let lock = entry.path().join(".cargo-build-lock");
        if fs::symlink_metadata(&lock).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file()) {
            return true;
        }
    }
    false
}

/// Verify that `unit_dir` is a valid build unit under `builds_root` (either has `CACHEDIR.TAG`
/// or sits at exact depth `<builds_root>/<xx>/<hash>` with a `<profile>/.cargo-build-lock` file).
pub fn is_valid_unit_dir(builds_root: &Path, unit_dir: &Path) -> bool {
    if has_cachedir_tag(unit_dir) {
        return true;
    }
    let Ok(rel) = unit_dir.strip_prefix(builds_root) else {
        return false;
    };
    if rel.components().count() == 2 {
        return has_profile_build_lock(unit_dir);
    }
    false
}

fn find_unit_dirs(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let sub = entry.path();
        if has_cachedir_tag(&sub) {
            out.push(sub);
        } else if depth == 1 && has_profile_build_lock(&sub) {
            // Exact depth <builds_root>/<xx>/<hash> with <profile>/.cargo-build-lock.
            out.push(sub);
        } else if depth + 1 < max_depth {
            find_unit_dirs(&sub, depth + 1, max_depth, out);
        }
    }
}

/// Measure a build unit: sum of regular file sizes, newest regular file mtime
/// (ignoring dirs and symlinks), and whether the unit is an empty skeleton
/// (only `CACHEDIR.TAG` and/or `.cargo-build-lock` / `.cargo-lock` regular files).
fn measure_unit(dir: &Path) -> (u64, u64, bool) {
    let mut total_bytes = 0u64;
    let mut newest_mtime = 0u64;
    let mut has_non_skeleton_file = false;
    let mut stack = vec![(dir.to_path_buf(), 0usize)];

    while let Some((cur, rel_depth)) = stack.pop() {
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
                stack.push((entry.path(), rel_depth + 1));
            } else if ft.is_file() {
                let name = entry.file_name();
                let is_skel_file = (rel_depth == 0
                    && (name == "CACHEDIR.TAG"
                        || name == ".cargo-build-lock"
                        || name == ".cargo-lock"))
                    || (rel_depth == 1 && (name == ".cargo-build-lock" || name == ".cargo-lock"));
                if !is_skel_file {
                    has_non_skeleton_file = true;
                }
                if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                    total_bytes = total_bytes.saturating_add(meta.len());
                    if let Ok(mtime) = meta.modified() {
                        let secs = system_time_to_unix(mtime);
                        if secs > newest_mtime {
                            newest_mtime = secs;
                        }
                    }
                }
            }
        }
    }

    (total_bytes, newest_mtime, !has_non_skeleton_file)
}

pub fn cmd_status(paths: &Paths, json: bool) -> Result<(), Error> {
    let config = JanitorConfig::load(paths)?;
    let now = now_unix();
    let index = Index::refresh(paths, &config, now, true);
    let mut units = scan_units(&paths.builds_root, &index, &config, now)?;
    units.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.id.cmp(&b.id)));

    let total_bytes: u64 = units.iter().map(|u| u.bytes).sum();
    let free_pct = free_disk_percent(&paths.builds_root);

    if json {
        print_status_json(paths, &config, total_bytes, free_pct, &units);
    } else {
        print_status_text(paths, &config, total_bytes, free_pct, &units, now);
    }
    Ok(())
}

fn print_status_json(
    paths: &Paths,
    config: &JanitorConfig,
    total_bytes: u64,
    free_pct: Option<f64>,
    units: &[BuildUnit],
) {
    let free_str = match free_pct {
        Some(v) => format_json_f64(v),
        None => "null".to_string(),
    };

    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!(
        "  \"builds_root\": {},\n",
        json_escape(&paths.builds_root.to_string_lossy())
    ));
    out.push_str(&format!("  \"total_bytes\": {total_bytes},\n"));
    out.push_str(&format!(
        "  \"max_total_bytes\": {},\n",
        config.max_total_bytes
    ));
    out.push_str(&format!("  \"free_percent\": {free_str},\n"));
    out.push_str("  \"units\": [");

    for (idx, u) in units.iter().enumerate() {
        if idx == 0 {
            out.push('\n');
        }
        let owner_json = match &u.owner {
            Some(p) => json_escape(&p.to_string_lossy()),
            None => "null".to_string(),
        };
        let comma = if idx + 1 < units.len() { "," } else { "" };
        out.push_str(&format!(
            "    {{\"id\": {}, \"path\": {}, \"bytes\": {}, \"last_used_unix\": {}, \"state\": {}, \"owner\": {}}}{comma}\n",
            json_escape(&u.id),
            json_escape(&u.path.to_string_lossy()),
            u.bytes,
            u.last_used_unix,
            json_escape(u.state.as_str()),
            owner_json
        ));
    }

    if units.is_empty() {
        out.push_str("]\n}\n");
    } else {
        out.push_str("  ]\n}\n");
    }
    print!("{out}");
}

fn print_status_text(
    paths: &Paths,
    config: &JanitorConfig,
    total_bytes: u64,
    free_pct: Option<f64>,
    units: &[BuildUnit],
    now: u64,
) {
    let free_str = match free_pct {
        Some(v) => format!("{v:.1}%"),
        None => "?".to_string(),
    };
    let build_dir_str = match check_cargo_build_dir(paths) {
        BuildDirStatus::Configured => "configured".to_string(),
        BuildDirStatus::Custom(v) => format!("custom ({v})"),
        BuildDirStatus::NotConfigured => "not configured".to_string(),
    };
    let service_str = if service::is_installed(paths) {
        "installed"
    } else {
        "not installed"
    };

    println!("Builds root:   {}", paths.builds_root.display());
    println!(
        "Total size:    {} / {}",
        format_bytes(total_bytes),
        format_bytes(config.max_total_bytes)
    );
    println!("Free disk:     {free_str}");
    println!("Cargo config:  {build_dir_str}");
    println!("Service:       {service_str}");
    if let Some(sccache_dir) = sccache_cache_dir(paths.home.as_deref()) {
        let sccache_bytes = dir_regular_file_size(&sccache_dir);
        println!(
            "sccache cache: {} ({})",
            format_bytes(sccache_bytes),
            sccache_dir.display()
        );
    }

    if units.is_empty() {
        println!("\n(no build units found)");
        return;
    }

    let rows: Vec<[String; 5]> = units
        .iter()
        .map(|u| {
            [
                u.id.clone(),
                format_bytes(u.bytes),
                format_age(now, u.last_used_unix),
                u.state.as_str().to_string(),
                u.owner
                    .as_ref()
                    .map_or_else(|| "?".to_string(), |p| p.to_string_lossy().into_owned()),
            ]
        })
        .collect();

    let headers = ["UNIT", "SIZE", "LAST USED", "STATE", "OWNER"];
    let mut widths = [
        headers[0].len(),
        headers[1].len(),
        headers[2].len(),
        headers[3].len(),
    ];
    for row in &rows {
        for i in 0..4 {
            widths[i] = widths[i].max(row[i].len());
        }
    }

    println!();
    println!(
        "{:<w0$}  {:>w1$}  {:>w2$}  {:<w3$}  {}",
        headers[0],
        headers[1],
        headers[2],
        headers[3],
        headers[4],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
    );
    for row in &rows {
        println!(
            "{:<w0$}  {:>w1$}  {:>w2$}  {:<w3$}  {}",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_lock_only_unit_at_exact_depth_and_skeleton_state() {
        let base =
            env::temp_dir().join(format!("cj-ut-scan-{}-{}", std::process::id(), now_unix()));
        let builds = base.join("builds");

        // Lock-only unit at exact depth <builds>/<xx>/<hash>/<profile>/.cargo-build-lock (no CACHEDIR.TAG)
        let lock_only = builds.join("ab").join("lockonly00000001");
        fs::create_dir_all(lock_only.join("debug").join("deps")).unwrap();
        fs::write(lock_only.join("debug").join(".cargo-build-lock"), "").unwrap();
        fs::write(lock_only.join("debug").join("deps").join("a.rlib"), b"1234").unwrap();

        // Skeleton unit (only CACHEDIR.TAG + lock file)
        let skel = builds.join("cd").join("skeleton00000002");
        fs::create_dir_all(skel.join("debug")).unwrap();
        fs::write(
            skel.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(skel.join("debug").join(".cargo-build-lock"), "").unwrap();

        // Wrong depth lock file (<builds>/shallow/debug/.cargo-build-lock) must NOT be treated as a unit
        let shallow = builds.join("shallow");
        fs::create_dir_all(shallow.join("debug")).unwrap();
        fs::write(shallow.join("debug").join(".cargo-build-lock"), "").unwrap();

        let cfg = JanitorConfig::defaults(None);
        let index = Index::default();
        let units = scan_units(&builds, &index, &cfg, now_unix()).unwrap();

        let u_lock = units
            .iter()
            .find(|u| u.id == "ab/lockonly00000001")
            .unwrap();
        assert!(!u_lock.is_skeleton);
        assert_eq!(u_lock.state, UnitState::Ok);

        let u_skel = units
            .iter()
            .find(|u| u.id == "cd/skeleton00000002")
            .unwrap();
        assert!(u_skel.is_skeleton);
        assert_eq!(u_skel.state, UnitState::Empty);

        assert!(
            !units.iter().any(|u| u.id == "shallow"),
            "wrong-depth lock dir must not be recognized as a unit"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn index_prunes_only_when_both_build_dir_and_workspace_missing() {
        let base =
            env::temp_dir().join(format!("cj-ut-prune-{}-{}", std::process::id(), now_unix()));
        let live_bd = base.join("bd_live");
        let live_ws = base.join("ws_live");
        fs::create_dir_all(&live_bd).unwrap();
        fs::create_dir_all(&live_ws).unwrap();

        let mut index = Index {
            entries: vec![
                IndexEntry {
                    build_dir: live_bd.clone(),
                    workspace_root: base.join("ws_gone"),
                    last_seen_unix: 100,
                },
                IndexEntry {
                    build_dir: base.join("bd_gone"),
                    workspace_root: live_ws.clone(),
                    last_seen_unix: 100,
                },
                IndexEntry {
                    build_dir: base.join("bd_both_gone"),
                    workspace_root: base.join("ws_both_gone"),
                    last_seen_unix: 100,
                },
            ],
        };

        assert!(index.prune());
        assert_eq!(index.entries.len(), 2);
        assert!(index.entries.iter().any(|e| e.build_dir == live_bd));
        assert!(index.entries.iter().any(|e| e.workspace_root == live_ws));

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_janitor_dir_skips_index_and_stamp_writes() {
        let base = env::temp_dir().join(format!(
            "cj-ut-symidx-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let cargo_home = base.join(".cargo");
        let target = base.join("outside_target");
        fs::create_dir_all(&cargo_home).unwrap();
        fs::create_dir_all(&target).unwrap();
        let janitor_dir = cargo_home.join("janitor");
        std::os::unix::fs::symlink(&target, &janitor_dir).unwrap();

        let index_path = janitor_dir.join("index.tsv");
        let stamp_path = janitor_dir.join("index.stamp");

        let mut index = Index::default();
        index.upsert(base.join("bd"), base.join("ws"), 12345);
        index.save(&index_path).unwrap();
        write_index_stamp(&stamp_path, 12345);

        assert!(
            !target.join("index.tsv").exists(),
            "must not write index.tsv through symlinked janitor dir"
        );
        assert!(
            !target.join("index.stamp").exists(),
            "must not write index.stamp through symlinked janitor dir"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
