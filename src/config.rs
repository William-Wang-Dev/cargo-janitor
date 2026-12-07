use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::util::{
    Error, OUR_BUILD_DIR, Paths, expand_tilde, find_executable_on_path, now_unix,
    parse_duration_secs, parse_size,
};

static TMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

pub const DEFAULT_JANITOR_TOML: &str = "\
max_total = \"50GiB\"        # all build units together
incremental_idle = \"1d\"    # strip */incremental after this idle time
remove_idle = \"7d\"         # remove whole unit after this idle time
recent_protect = \"1h\"      # size rule never removes units used this recently
min_free_percent = 5       # below this free disk %, remove LRU units regardless of age
scan_roots = [\"~\"]         # where to look for Cargo workspaces (for owner/orphan detection)
scan_depth = 5
";

#[derive(Debug, Clone)]
pub struct JanitorConfig {
    pub max_total_bytes: u64,
    pub incremental_idle_secs: u64,
    pub remove_idle_secs: u64,
    pub recent_protect_secs: u64,
    pub min_free_percent: f64,
    pub scan_roots: Vec<PathBuf>,
    pub scan_depth: usize,
}

impl JanitorConfig {
    pub fn defaults(home: Option<&Path>) -> Self {
        Self {
            max_total_bytes: 50 * 1024 * 1024 * 1024,
            incremental_idle_secs: 86_400,
            remove_idle_secs: 7 * 86_400,
            recent_protect_secs: 3600,
            min_free_percent: 5.0,
            scan_roots: home.map(|h| vec![h.to_path_buf()]).unwrap_or_default(),
            scan_depth: 5,
        }
    }

    pub fn load(paths: &Paths) -> Result<Self, Error> {
        if !paths.janitor_config.exists() {
            return Ok(Self::defaults(paths.home.as_deref()));
        }
        let text = fs::read_to_string(&paths.janitor_config)
            .map_err(|e| Error::io(format!("reading {}", paths.janitor_config.display()), e))?;
        Self::parse(&text, paths.home.as_deref())
            .map_err(|msg| Error::runtime(format!("{}: {msg}", paths.janitor_config.display())))
    }

    pub fn parse(text: &str, home: Option<&Path>) -> Result<Self, String> {
        let mut cfg = Self::defaults(home);
        for (line_no, raw_line) in text.lines().enumerate() {
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() || line.starts_with('[') {
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once('=') else {
                return Err(format!("line {}: expected key = value", line_no + 1));
            };
            let key = raw_key.trim();
            let val = raw_val.trim();

            match key {
                "max_total" => {
                    let s = parse_toml_string_or_bare(val)
                        .map_err(|e| format!("line {} (max_total): {e}", line_no + 1))?;
                    cfg.max_total_bytes = parse_size(&s)
                        .map_err(|e| format!("line {} (max_total): {e}", line_no + 1))?;
                }
                "incremental_idle" => {
                    let s = parse_toml_string_or_bare(val)
                        .map_err(|e| format!("line {} (incremental_idle): {e}", line_no + 1))?;
                    cfg.incremental_idle_secs = parse_duration_secs(&s)
                        .map_err(|e| format!("line {} (incremental_idle): {e}", line_no + 1))?;
                }
                "remove_idle" => {
                    let s = parse_toml_string_or_bare(val)
                        .map_err(|e| format!("line {} (remove_idle): {e}", line_no + 1))?;
                    cfg.remove_idle_secs = parse_duration_secs(&s)
                        .map_err(|e| format!("line {} (remove_idle): {e}", line_no + 1))?;
                }
                "recent_protect" => {
                    let s = parse_toml_string_or_bare(val)
                        .map_err(|e| format!("line {} (recent_protect): {e}", line_no + 1))?;
                    cfg.recent_protect_secs = parse_duration_secs(&s)
                        .map_err(|e| format!("line {} (recent_protect): {e}", line_no + 1))?;
                }
                "min_free_percent" => {
                    let v: f64 = val.parse().map_err(|_| {
                        format!("line {} (min_free_percent): invalid number", line_no + 1)
                    })?;
                    if !v.is_finite() || !(0.0..=100.0).contains(&v) {
                        return Err(format!(
                            "line {} (min_free_percent): must be between 0 and 100",
                            line_no + 1
                        ));
                    }
                    cfg.min_free_percent = v;
                }
                "scan_roots" => {
                    let items = parse_toml_string_array(val)
                        .map_err(|e| format!("line {} (scan_roots): {e}", line_no + 1))?;
                    cfg.scan_roots = items
                        .into_iter()
                        .filter_map(|s| expand_tilde(&s, home))
                        .collect();
                }
                "scan_depth" => {
                    cfg.scan_depth = val.parse().map_err(|_| {
                        format!("line {} (scan_depth): invalid integer", line_no + 1)
                    })?;
                }
                _ => {
                    // Unknown keys are ignored per spec.
                }
            }
        }
        Ok(cfg)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildDirStatus {
    Configured,
    Custom(String),
    NotConfigured,
}

pub fn check_cargo_build_dir(paths: &Paths) -> BuildDirStatus {
    let Ok(text) = fs::read_to_string(&paths.cargo_config) else {
        return BuildDirStatus::NotConfigured;
    };
    let info = inspect_cargo_config(&text);
    match info.build_dir {
        Some(loc) if loc.value == OUR_BUILD_DIR => BuildDirStatus::Configured,
        Some(loc) => BuildDirStatus::Custom(loc.value),
        None => BuildDirStatus::NotConfigured,
    }
}

#[derive(Debug)]
struct BuildDirLoc {
    line_idx: usize,
    is_dotted_top_level: bool,
    value: String,
}

#[derive(Debug)]
struct CargoConfigInfo {
    build_insert_after: Option<usize>,
    top_level_build_line: Option<usize>,
    build_dir: Option<BuildDirLoc>,
    has_rustc_wrapper: bool,
}

struct UnsupportedToml {
    reason: &'static str,
    has_quoted_build_dir: bool,
    has_rustc_wrapper: bool,
}

/// Detect TOML constructs that our line-based editor cannot safely modify without risking breakage.
fn detect_unsupported_toml(content: &str) -> Option<UnsupportedToml> {
    if content.contains("\"\"\"") || content.contains("'''") {
        return Some(UnsupportedToml {
            reason: "multi-line string (\"\"\" or ''')",
            has_quoted_build_dir: false,
            has_rustc_wrapper: false,
        });
    }

    let mut section = String::new();
    let mut reason: Option<&'static str> = None;
    let mut has_quoted_build_dir = false;
    let mut has_rustc_wrapper = false;

    for raw_line in content.lines() {
        let stripped = strip_toml_comment(raw_line).trim();
        if stripped.is_empty() {
            continue;
        }
        if let Some(table) = parse_table_header(stripped) {
            if table == "\"build\"" || table == "'build'" {
                reason.get_or_insert("quoted [build] table header");
            }
            section = table;
            continue;
        }
        let Some((raw_key, _)) = stripped.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if section.is_empty() && matches!(key, "build" | "\"build\"" | "'build'") {
            reason.get_or_insert("top-level `build =` key");
        }
        if key.contains("\"build-dir\"")
            || key.contains("'build-dir'")
            || (section.is_empty()
                && (key.starts_with("\"build\".") || key.starts_with("'build'."))
                && key.ends_with("build-dir"))
        {
            has_quoted_build_dir = true;
            reason.get_or_insert("quoted build-dir key");
        }
        if key.contains("\"rustc-wrapper\"")
            || key.contains("'rustc-wrapper'")
            || (section == "build" && key == "rustc-wrapper")
            || (section.is_empty() && key == "build.rustc-wrapper")
        {
            has_rustc_wrapper = true;
            if key.contains("\"rustc-wrapper\"") || key.contains("'rustc-wrapper'") {
                reason.get_or_insert("quoted rustc-wrapper key");
            }
        }
    }

    reason.map(|reason| UnsupportedToml {
        reason,
        has_quoted_build_dir,
        has_rustc_wrapper,
    })
}

fn inspect_cargo_config(content: &str) -> CargoConfigInfo {
    let mut section = String::new();
    let mut build_insert_after = None;
    let mut top_level_build_line = None;
    let mut build_dir = None;
    let mut has_rustc_wrapper = false;

    for (idx, raw_line) in content.lines().enumerate() {
        let stripped = strip_toml_comment(raw_line).trim();
        if stripped.is_empty() {
            continue;
        }
        if let Some(table) = parse_table_header(stripped) {
            section = table;
            if section == "build" && build_insert_after.is_none() {
                build_insert_after = Some(idx);
            }
            continue;
        }

        if section == "build" {
            build_insert_after = Some(idx);
        }

        let Some((raw_key, raw_val)) = stripped.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();

        if section.is_empty() {
            if key.starts_with("build.") {
                top_level_build_line = Some(idx);
            }
            if key == "build.build-dir" {
                let parsed = parse_toml_string_or_bare(val).unwrap_or_else(|_| val.to_string());
                build_dir = Some(BuildDirLoc {
                    line_idx: idx,
                    is_dotted_top_level: true,
                    value: parsed,
                });
            } else if key == "build.rustc-wrapper" {
                has_rustc_wrapper = true;
            }
        } else if section == "build" {
            if key == "build-dir" {
                let parsed = parse_toml_string_or_bare(val).unwrap_or_else(|_| val.to_string());
                build_dir = Some(BuildDirLoc {
                    line_idx: idx,
                    is_dotted_top_level: false,
                    value: parsed,
                });
            } else if key == "rustc-wrapper" {
                has_rustc_wrapper = true;
            }
        }
    }

    CargoConfigInfo {
        build_insert_after,
        top_level_build_line,
        build_dir,
        has_rustc_wrapper,
    }
}

#[derive(Debug)]
pub struct EditResult {
    pub new_content: String,
    pub changed: bool,
    pub warning: Option<String>,
    pub refused: bool,
}

pub fn edit_cargo_config(existing: Option<&str>, add_sccache: bool, force: bool) -> EditResult {
    let original = existing.unwrap_or("");

    if let Some(unsupported) = detect_unsupported_toml(original) {
        let reason = unsupported.reason;
        let mut msg = if unsupported.has_quoted_build_dir {
            format!(
                "warning: cannot safely auto-edit config.toml ({reason}); replace the existing build-dir key in [build] with:\n  build-dir = \"{OUR_BUILD_DIR}\""
            )
        } else {
            format!(
                "warning: cannot safely auto-edit config.toml ({reason}); add these lines manually:\n  [build]\n  build-dir = \"{OUR_BUILD_DIR}\""
            )
        };
        if add_sccache && !unsupported.has_rustc_wrapper {
            if unsupported.has_quoted_build_dir {
                msg.push_str("\nand add in [build]:\n  rustc-wrapper = \"sccache\"");
            } else {
                msg.push_str("\n  rustc-wrapper = \"sccache\"");
            }
        }
        return EditResult {
            new_content: original.to_string(),
            changed: false,
            warning: Some(msg),
            refused: true,
        };
    }

    let eol = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let had_trailing_nl = existing.is_none() || original.is_empty() || original.ends_with('\n');

    let info = inspect_cargo_config(original);

    let mut lines: Vec<String> = original.lines().map(ToString::to_string).collect();
    let mut to_add_in_build: Vec<(&str, String)> = Vec::new();
    let mut warning = None;
    let mut changed = false;

    match info.build_dir {
        Some(loc) if loc.value == OUR_BUILD_DIR => {}
        Some(loc) => {
            if force {
                let key_name = if loc.is_dotted_top_level {
                    "build.build-dir"
                } else {
                    "build-dir"
                };
                lines[loc.line_idx] = format!("{key_name} = \"{OUR_BUILD_DIR}\"");
                changed = true;
            } else {
                warning = Some(format!(
                    "warning: build-dir is already set to {:?}; keeping existing value (pass --force to replace)",
                    loc.value
                ));
            }
        }
        None => {
            to_add_in_build.push(("build-dir", format!("\"{OUR_BUILD_DIR}\"")));
            changed = true;
        }
    }

    if add_sccache && !info.has_rustc_wrapper {
        to_add_in_build.push(("rustc-wrapper", "\"sccache\"".to_string()));
        changed = true;
    }

    if !to_add_in_build.is_empty() {
        if let Some(insert_after) = info.build_insert_after {
            let insert_pos = insert_after + 1;
            for (offset, (k, v)) in to_add_in_build.into_iter().enumerate() {
                lines.insert(insert_pos + offset, format!("{k} = {v}"));
            }
        } else if let Some(top_line) = info.top_level_build_line {
            let insert_pos = top_line + 1;
            for (offset, (k, v)) in to_add_in_build.into_iter().enumerate() {
                lines.insert(insert_pos + offset, format!("build.{k} = {v}"));
            }
        } else {
            if !lines.is_empty() && !lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push("[build]".to_string());
            for (k, v) in to_add_in_build {
                lines.push(format!("{k} = {v}"));
            }
        }
    }

    let new_content = if !changed && existing.is_some() {
        original.to_string()
    } else if lines.is_empty() {
        String::new()
    } else {
        let mut out = lines.join(eol);
        if had_trailing_nl {
            out.push_str(eol);
        }
        out
    };

    EditResult {
        new_content,
        changed,
        warning,
        refused: false,
    }
}

#[derive(Debug, Default)]
pub struct InitOptions {
    pub dry_run: bool,
    pub no_sccache: bool,
    pub force: bool,
}

pub fn cmd_init(paths: &Paths, opts: InitOptions) -> Result<(), Error> {
    let existing = if paths.cargo_config.exists() {
        Some(
            fs::read_to_string(&paths.cargo_config)
                .map_err(|e| Error::io(format!("reading {}", paths.cargo_config.display()), e))?,
        )
    } else {
        None
    };

    let want_sccache = !opts.no_sccache && find_sccache_on_path();
    let edit = edit_cargo_config(existing.as_deref(), want_sccache, opts.force);

    if let Some(warn) = &edit.warning {
        eprintln!("cargo-janitor: {warn}");
    }

    if edit.refused {
        return Ok(());
    }

    let need_janitor_toml = !paths.janitor_config.exists();
    let need_builds_dir = !paths.builds_root.is_dir();

    if opts.dry_run {
        if edit.changed {
            println!("would update {}:", paths.cargo_config.display());
            print!("{}", edit.new_content);
            if !edit.new_content.ends_with('\n') {
                println!();
            }
        } else if edit.warning.is_none() {
            println!("{} is already configured", paths.cargo_config.display());
        }
        if need_janitor_toml {
            println!("would create {}", paths.janitor_config.display());
        }
        if need_builds_dir {
            println!("would create {}", paths.builds_root.display());
        }
        println!("hint: run `cargo-janitor service install` to run cleanup in the background");
        return Ok(());
    }

    if edit.changed {
        fs::create_dir_all(&paths.cargo_home)
            .map_err(|e| Error::io(format!("creating {}", paths.cargo_home.display()), e))?;
        if existing.is_some() {
            let backup_path = unique_backup_path(&paths.cargo_home, now_unix());
            fs::copy(&paths.cargo_config, &backup_path).map_err(|e| {
                Error::io(
                    format!(
                        "backing up {} to {}",
                        paths.cargo_config.display(),
                        backup_path.display()
                    ),
                    e,
                )
            })?;
            println!("backed up {}", backup_path.display());
        }
        atomic_write_preserving_symlink(&paths.cargo_config, &edit.new_content)?;
        println!("updated {}", paths.cargo_config.display());
    } else if edit.warning.is_none() {
        println!("{} is already configured", paths.cargo_config.display());
    }

    if need_janitor_toml {
        fs::create_dir_all(&paths.cargo_home)
            .map_err(|e| Error::io(format!("creating {}", paths.cargo_home.display()), e))?;
        fs::write(&paths.janitor_config, DEFAULT_JANITOR_TOML)
            .map_err(|e| Error::io(format!("writing {}", paths.janitor_config.display()), e))?;
        println!("created {}", paths.janitor_config.display());
    }

    if need_builds_dir {
        fs::create_dir_all(&paths.builds_root)
            .map_err(|e| Error::io(format!("creating {}", paths.builds_root.display()), e))?;
    }

    println!("hint: run `cargo-janitor service install` to run cleanup in the background");
    Ok(())
}

fn unique_backup_path(cargo_home: &Path, secs: u64) -> PathBuf {
    let first = cargo_home.join(format!("config.toml.bak-janitor-{secs}"));
    if fs::symlink_metadata(&first).is_err() {
        return first;
    }
    let mut counter = 1u64;
    loop {
        let candidate = cargo_home.join(format!("config.toml.bak-janitor-{secs}-{counter}"));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
        counter += 1;
    }
}

/// Write `content` via a temp file in the target's directory and rename it in place.
/// If `path` is a symlink, writes through to its target instead of replacing the symlink.
fn atomic_write_preserving_symlink(path: &Path, content: &str) -> Result<(), Error> {
    let target = resolve_write_target(path)?;
    let parent = target.parent().ok_or_else(|| {
        Error::runtime(format!(
            "cannot determine parent directory for {}",
            target.display()
        ))
    })?;
    fs::create_dir_all(parent)
        .map_err(|e| Error::io(format!("creating {}", parent.display()), e))?;

    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());

    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".config.toml.janitor-tmp-{}-{n}", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> Result<(), Error> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| Error::io(format!("creating temp file {}", tmp_path.display()), e))?;
        if let Some(perms) = existing_perms {
            let _ = fs::set_permissions(&tmp_path, perms);
        }
        f.write_all(content.as_bytes())
            .map_err(|e| Error::io(format!("writing {}", tmp_path.display()), e))?;
        let _ = f.sync_all();
        drop(f);
        fs::rename(&tmp_path, &target).map_err(|e| {
            Error::io(
                format!("renaming {} to {}", tmp_path.display(), target.display()),
                e,
            )
        })
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn resolve_write_target(path: &Path) -> Result<PathBuf, Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => match fs::canonicalize(path) {
            Ok(canon) => Ok(canon),
            Err(_) => {
                let link_target = fs::read_link(path)
                    .map_err(|e| Error::io(format!("reading symlink {}", path.display()), e))?;
                if link_target.is_absolute() {
                    Ok(link_target)
                } else {
                    Ok(path.parent().unwrap_or(Path::new(".")).join(link_target))
                }
            }
        },
        _ => Ok(path.to_path_buf()),
    }
}

pub fn find_sccache_on_path() -> bool {
    find_executable_on_path("sccache").is_some()
}

pub fn sccache_cache_dir(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(val) = env::var_os("SCCACHE_DIR")
        && !val.is_empty()
    {
        let p = PathBuf::from(val);
        return p.is_dir().then_some(p);
    }

    let default_dir = if cfg!(target_os = "macos") {
        home.map(|h| h.join("Library").join("Caches").join("Mozilla.sccache"))
    } else if cfg!(target_os = "windows") {
        env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|d| PathBuf::from(d).join("Mozilla").join("sccache"))
    } else {
        home.map(|h| h.join(".cache").join("sccache"))
    };

    default_dir.filter(|p| p.is_dir())
}

fn parse_table_header(trimmed: &str) -> Option<String> {
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return None;
    }
    if trimmed.starts_with("[[") {
        // Array of tables; never equals "build" for our purposes.
        return Some(trimmed.to_string());
    }
    let inner = trimmed[1..trimmed.len() - 1].trim();
    if inner.is_empty() {
        return None;
    }
    Some(inner.to_string())
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escape {
            escape = false;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' => return &line[..i],
                _ => {}
            }
        }
    }
    line
}

fn parse_toml_string_or_bare(val: &str) -> Result<String, String> {
    let v = val.trim();
    if v.starts_with('"') {
        let mut idx = 0;
        let s = parse_toml_double_string(v, &mut idx)?;
        if !v[idx..].trim().is_empty() {
            return Err("trailing characters after string".to_string());
        }
        Ok(s)
    } else if let Some(rest) = v.strip_prefix('\'') {
        let Some(end) = rest.find('\'') else {
            return Err("unterminated single-quoted string".to_string());
        };
        if !rest[end + 1..].trim().is_empty() {
            return Err("trailing characters after string".to_string());
        }
        Ok(rest[..end].to_string())
    } else {
        Ok(v.to_string())
    }
}

fn parse_toml_double_string(s: &str, idx: &mut usize) -> Result<String, String> {
    let bytes = s.as_bytes();
    if *idx >= bytes.len() || bytes[*idx] != b'"' {
        return Err("expected '\"'".to_string());
    }
    *idx += 1;
    let mut out = String::new();
    while *idx < bytes.len() {
        let b = bytes[*idx];
        if b == b'"' {
            *idx += 1;
            return Ok(out);
        }
        if b == b'\\' {
            *idx += 1;
            if *idx >= bytes.len() {
                return Err("unterminated escape sequence".to_string());
            }
            match bytes[*idx] {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                other => {
                    out.push('\\');
                    out.push(other as char);
                }
            }
            *idx += 1;
        } else {
            let ch = s[*idx..].chars().next().ok_or("invalid utf-8")?;
            out.push(ch);
            *idx += ch.len_utf8();
        }
    }
    Err("unterminated string".to_string())
}

fn parse_toml_string_array(val: &str) -> Result<Vec<String>, String> {
    let v = val.trim();
    if !v.starts_with('[') || !v.ends_with(']') {
        return Err("expected array [...]".to_string());
    }
    let inner = v[1..v.len() - 1].trim();
    let mut out = Vec::new();
    let bytes = inner.as_bytes();
    let mut idx = 0;

    while idx < bytes.len() {
        while idx < bytes.len() && (bytes[idx].is_ascii_whitespace() || bytes[idx] == b',') {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        if bytes[idx] == b'"' {
            out.push(parse_toml_double_string(inner, &mut idx)?);
        } else if bytes[idx] == b'\'' {
            idx += 1;
            let start = idx;
            while idx < bytes.len() && bytes[idx] != b'\'' {
                idx += 1;
            }
            if idx >= bytes.len() {
                return Err("unterminated single-quoted string in array".to_string());
            }
            out.push(inner[start..idx].to_string());
            idx += 1;
        } else {
            return Err("expected quoted string element in array".to_string());
        }
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len() {
            if bytes[idx] == b',' {
                idx += 1;
            } else {
                return Err("expected ',' between array elements".to_string());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_default_janitor_toml() {
        let home = Path::new("/home/tester");
        let cfg = JanitorConfig::parse(DEFAULT_JANITOR_TOML, Some(home)).unwrap();
        assert_eq!(cfg.max_total_bytes, 50 * 1024 * 1024 * 1024);
        assert_eq!(cfg.incremental_idle_secs, 86_400);
        assert_eq!(cfg.remove_idle_secs, 7 * 86_400);
        assert_eq!(cfg.recent_protect_secs, 3600);
        assert!((cfg.min_free_percent - 5.0).abs() < f64::EPSILON);
        assert_eq!(cfg.scan_roots, vec![PathBuf::from("/home/tester")]);
        assert_eq!(cfg.scan_depth, 5);
    }

    #[test]
    fn parse_custom_janitor_toml_ignores_unknown() {
        let home = Path::new("/home/tester");
        let text = r#"
            # comment
            max_total = "10MiB"
            unknown_key = "ignored"
            scan_roots = ["~/code", "/tmp/a#b"]
            scan_depth = 2
        "#;
        let cfg = JanitorConfig::parse(text, Some(home)).unwrap();
        assert_eq!(cfg.max_total_bytes, 10 * 1024 * 1024);
        assert_eq!(
            cfg.scan_roots,
            vec![
                PathBuf::from("/home/tester/code"),
                PathBuf::from("/tmp/a#b")
            ]
        );
        assert_eq!(cfg.scan_depth, 2);
    }

    #[test]
    fn edit_cargo_config_dotted_build_dir() {
        let orig = "build.build-dir = \"/custom/path\"\n";
        let res = edit_cargo_config(Some(orig), false, false);
        assert!(!res.changed);
        assert!(!res.refused);
        assert!(res.warning.as_deref().unwrap().contains("build-dir"));

        let res_force = edit_cargo_config(Some(orig), false, true);
        assert!(res_force.changed);
        assert!(res_force.new_content.contains(OUR_BUILD_DIR));
        assert!(!res_force.new_content.contains("/custom/path"));
    }

    #[test]
    fn edit_cargo_config_dotted_build_dir_matches_ours() {
        let orig = format!("build.build-dir = \"{OUR_BUILD_DIR}\"\n");
        let res = edit_cargo_config(Some(&orig), false, false);
        assert!(!res.changed);
        assert!(res.warning.is_none());
    }

    #[test]
    fn edit_refuses_unsupported_toml_constructs() {
        let cases = [
            "build = { jobs = 4 }\n",
            "build={ jobs = 4 }\n",
            "[build]\n\"build-dir\" = \"/x\"\n",
            "[build]\n'build-dir' = '/x'\n",
            "[build]\n\"rustc-wrapper\" = \"sccache\"\n",
            "[alias]\nx = \"\"\"\n[build]\n\"\"\"\n",
            "[alias]\nx = '''\n[build]\n'''\n",
            "[\"build\"]\njobs = 4\n",
            "['build']\njobs = 4\n",
        ];
        for orig in cases {
            let res = edit_cargo_config(Some(orig), false, true);
            assert!(res.refused, "should refuse:\n{orig}");
            assert!(!res.changed, "should not change:\n{orig}");
            assert_eq!(res.new_content, orig);
            let warn = res.warning.as_deref().unwrap();
            assert!(warn.contains("[build]"), "warning missing [build]: {warn}");
            assert!(
                warn.contains(OUR_BUILD_DIR),
                "warning missing build-dir line: {warn}"
            );
        }
    }

    #[test]
    fn edit_refuses_quoted_build_dir_with_replace_instruction() {
        for orig in [
            "[build]\n\"build-dir\" = \"/x\"\n",
            "[build]\n'build-dir' = '/x'\n",
            "build.\"build-dir\" = \"/x\"\n",
            "\"build\".build-dir = \"/x\"\n",
            "[build]\n\"rustc-wrapper\" = \"sccache\"\n\"build-dir\" = \"/x\"\n",
        ] {
            let res = edit_cargo_config(Some(orig), false, false);
            assert!(res.refused, "should refuse:\n{orig}");
            let warn = res.warning.as_deref().unwrap();
            assert!(
                warn.to_ascii_lowercase().contains("replace"),
                "expected replace instruction for:\n{orig}\ngot:\n{warn}"
            );
            assert!(
                !warn.contains("add these lines manually"),
                "must not say add these lines manually for:\n{orig}\ngot:\n{warn}"
            );
            assert!(warn.contains(OUR_BUILD_DIR));
        }
    }

    #[test]
    fn edit_preserves_crlf_and_missing_trailing_newline() {
        let crlf_trailing = "[build]\r\njobs = 4\r\n\r\n[net]\r\nretry = 3\r\n";
        let res = edit_cargo_config(Some(crlf_trailing), false, false);
        assert!(res.changed);
        let expected = format!(
            "[build]\r\njobs = 4\r\nbuild-dir = \"{OUR_BUILD_DIR}\"\r\n\r\n[net]\r\nretry = 3\r\n"
        );
        assert_eq!(res.new_content, expected);

        let crlf_no_trailing = "[build]\r\njobs = 4\r\n\r\n[net]\r\nretry = 3";
        let res2 = edit_cargo_config(Some(crlf_no_trailing), false, false);
        assert!(res2.changed);
        let expected2 = format!(
            "[build]\r\njobs = 4\r\nbuild-dir = \"{OUR_BUILD_DIR}\"\r\n\r\n[net]\r\nretry = 3"
        );
        assert_eq!(res2.new_content, expected2);
        assert!(!res2.new_content.ends_with('\n'));

        let lf_no_trailing = "[alias]\nb = \"build\"";
        let res3 = edit_cargo_config(Some(lf_no_trailing), false, false);
        assert!(res3.changed);
        assert_eq!(
            res3.new_content,
            format!("[alias]\nb = \"build\"\n\n[build]\nbuild-dir = \"{OUR_BUILD_DIR}\"")
        );
    }

    #[test]
    fn unique_backup_adds_counter_on_collision() {
        let base = env::temp_dir().join(format!("cj-ut-bak-{}-{}", std::process::id(), now_unix()));
        fs::create_dir_all(&base).unwrap();
        let p1 = unique_backup_path(&base, 12345);
        assert!(p1.ends_with("config.toml.bak-janitor-12345"));
        fs::write(&p1, "first").unwrap();
        let p2 = unique_backup_path(&base, 12345);
        assert!(p2.ends_with("config.toml.bak-janitor-12345-1"));
        fs::write(&p2, "second").unwrap();
        let p3 = unique_backup_path(&base, 12345);
        assert!(p3.ends_with("config.toml.bak-janitor-12345-2"));
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_symlink() {
        let base = env::temp_dir().join(format!("cj-ut-sym-{}-{}", std::process::id(), now_unix()));
        fs::create_dir_all(&base).unwrap();
        let real_target = base.join("real-config.toml");
        fs::write(&real_target, "[build]\njobs = 2\n").unwrap();
        let link = base.join("config.toml");
        std::os::unix::fs::symlink(&real_target, &link).unwrap();

        atomic_write_preserving_symlink(&link, "[build]\njobs = 4\n").unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "config.toml must remain a symlink"
        );
        assert_eq!(
            fs::read_to_string(&real_target).unwrap(),
            "[build]\njobs = 4\n"
        );
        let _ = fs::remove_dir_all(&base);
    }
}
