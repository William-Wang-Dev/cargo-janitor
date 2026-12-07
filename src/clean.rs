use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::config::JanitorConfig;
use crate::scan::{BuildUnit, Index, is_valid_unit_dir, scan_units, try_lock_unit};
use crate::util::{
    Error, Paths, dir_regular_file_size, format_bytes, free_disk_percent, now_unix,
    path_to_slash_id, remove_empty_bucket_dir, safe_clean_unit_keep_skeleton,
    safe_finish_remove_unit_skeleton, safe_remove_dir_all,
};

struct CleanupState {
    units: Vec<BuildUnit>,
    removed: Vec<bool>,
    reported_busy: Vec<bool>,
    total_bytes: u64,
    freed_bytes: u64,
    actions: usize,
    log_lines: Vec<String>,
    dry_run: bool,
    now: u64,
}

impl CleanupState {
    fn new(units: Vec<BuildUnit>, dry_run: bool, now: u64) -> Self {
        // Skeletons count ~0 bytes and are excluded from size/pressure budgets.
        let total_bytes = units
            .iter()
            .filter(|u| !u.is_skeleton)
            .map(|u| u.bytes)
            .sum();
        let n = units.len();
        Self {
            units,
            removed: vec![false; n],
            reported_busy: vec![false; n],
            total_bytes,
            freed_bytes: 0,
            actions: 0,
            log_lines: Vec::new(),
            dry_run,
            now,
        }
    }

    fn report_busy_once(&mut self, idx: usize) {
        if !self.reported_busy[idx] {
            self.reported_busy[idx] = true;
            println!("skip (busy) {}", self.units[idx].id);
        }
    }

    fn is_available(&self, idx: usize) -> bool {
        !self.removed[idx] && !self.units[idx].busy
    }

    fn is_non_skeleton_available(&self, idx: usize) -> bool {
        self.is_available(idx) && !self.units[idx].is_skeleton
    }

    fn remove_unit(&mut self, paths: &Paths, idx: usize, reason: &str, full_delete: bool) -> bool {
        if !self.is_available(idx) {
            return false;
        }
        let unit_path = self.units[idx].path.clone();
        let unit_id = self.units[idx].id.clone();
        let bytes = self.units[idx].bytes;
        let was_skeleton = self.units[idx].is_skeleton;

        if !is_valid_unit_dir(&paths.builds_root, &unit_path) {
            return false;
        }

        let Some(locks) = try_lock_unit(&unit_path) else {
            self.units[idx].busy = true;
            self.report_busy_once(idx);
            return false;
        };

        if self.dry_run {
            drop(locks);
            println!(
                "would remove ({reason}): {unit_id} ({})",
                format_bytes(bytes)
            );
        } else {
            // Phase 1: remove all build artifacts while keeping CACHEDIR.TAG and lock files intact.
            if let Err(err) = safe_clean_unit_keep_skeleton(&paths.builds_root, &unit_path) {
                drop(locks);
                println!("skip (error: {err}) {unit_id}");
                return false;
            }

            if full_delete {
                // On Windows, mandatory locks prevent deleting the lock file while open,
                // so drop locks only after all non-lock files are gone. On Unix, hold
                // locks across the entire deletion.
                #[cfg(windows)]
                drop(locks);

                if let Err(err) = safe_finish_remove_unit_skeleton(&paths.builds_root, &unit_path) {
                    #[cfg(not(windows))]
                    drop(locks);
                    println!("skip (error: {err}) {unit_id}");
                    return false;
                }

                #[cfg(not(windows))]
                drop(locks);

                remove_empty_bucket_dir(&paths.builds_root, &unit_path);
            } else {
                drop(locks);
            }

            println!("remove ({reason}): {unit_id} ({})", format_bytes(bytes));
            self.log_lines.push(format!(
                "{}\tremove:{reason}\t{}\t{bytes}\n",
                self.now,
                unit_path.display()
            ));
        }

        self.removed[idx] = true;
        if !was_skeleton {
            self.total_bytes = self.total_bytes.saturating_sub(bytes);
        }
        self.freed_bytes = self.freed_bytes.saturating_add(bytes);
        self.actions += 1;
        true
    }

    fn strip_incremental(&mut self, paths: &Paths, idx: usize) {
        if !self.is_non_skeleton_available(idx) {
            return;
        }
        let unit_path = self.units[idx].path.clone();
        let unit_id = self.units[idx].id.clone();
        if !is_valid_unit_dir(&paths.builds_root, &unit_path) {
            return;
        }

        let inc_dirs = find_incremental_dirs(&unit_path);
        if inc_dirs.is_empty() {
            return;
        }

        let Some(locks) = try_lock_unit(&unit_path) else {
            self.units[idx].busy = true;
            self.report_busy_once(idx);
            return;
        };

        for inc_dir in inc_dirs {
            if inc_dir.file_name() != Some(OsStr::new("incremental")) {
                continue;
            }
            let bytes = dir_regular_file_size(&inc_dir);
            let rel_display = inc_dir
                .strip_prefix(&unit_path)
                .map(|r| format!("{unit_id}/{}", path_to_slash_id(r)))
                .unwrap_or_else(|_| inc_dir.to_string_lossy().into_owned());

            if self.dry_run {
                println!(
                    "would strip (incremental): {rel_display} ({})",
                    format_bytes(bytes)
                );
            } else {
                if let Err(err) = safe_remove_dir_all(&paths.builds_root, &inc_dir) {
                    println!("skip (error: {err}) {rel_display}");
                    continue;
                }
                println!(
                    "strip (incremental): {rel_display} ({})",
                    format_bytes(bytes)
                );
                self.log_lines.push(format!(
                    "{}\tstrip:incremental\t{}\t{bytes}\n",
                    self.now,
                    inc_dir.display()
                ));
            }

            self.units[idx].bytes = self.units[idx].bytes.saturating_sub(bytes);
            self.total_bytes = self.total_bytes.saturating_sub(bytes);
            self.freed_bytes = self.freed_bytes.saturating_add(bytes);
            self.actions += 1;
        }

        drop(locks);
    }

    fn flush_log(&self, paths: &Paths) -> Result<(), Error> {
        if self.dry_run || self.log_lines.is_empty() {
            return Ok(());
        }
        if let Some(parent) = paths.log_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| Error::io(format!("creating {}", parent.display()), e))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&paths.log_path)
            .map_err(|e| Error::io(format!("opening {}", paths.log_path.display()), e))?;
        for line in &self.log_lines {
            file.write_all(line.as_bytes())
                .map_err(|e| Error::io(format!("writing {}", paths.log_path.display()), e))?;
        }
        Ok(())
    }
}

pub fn cmd_run(paths: &Paths, dry_run: bool) -> Result<(), Error> {
    let config = JanitorConfig::load(paths)?;
    let now = now_unix();

    // 1. Refresh index at most once per hour in `run`.
    let mut index = Index::refresh(paths, &config, now, false);

    // 2. List units. Fail only if scanning itself failed.
    let units = scan_units(&paths.builds_root, &index, &config, now)?;
    let mut state = CleanupState::new(units, dry_run, now);

    // 3. Report and skip every busy unit in every rule.
    for i in 0..state.units.len() {
        if state.units[i].busy {
            state.report_busy_once(i);
        }
    }

    // 4. Orphan: owner known and <owner>/Cargo.toml missing -> remove whole unit completely
    //    (including skeletons).
    for i in 0..state.units.len() {
        if state.is_available(i) && state.units[i].is_orphan() {
            state.remove_unit(paths, i, "orphan", true);
        }
    }

    // 5. Idle: now - last_used > remove_idle -> remove unit.
    //    For live-owned units, leave a skeleton (CACHEDIR.TAG + lock files) to avoid
    //    unlinking an active lock inode; for unowned units, delete completely (tag/locks last).
    for i in 0..state.units.len() {
        if state.is_non_skeleton_available(i)
            && now.saturating_sub(state.units[i].last_used_unix) > config.remove_idle_secs
        {
            let full_delete = state.units[i].owner.is_none();
            state.remove_unit(paths, i, "idle", full_delete);
        }
    }

    // 6. Stale incremental: now - last_used > incremental_idle -> strip incremental dirs.
    for i in 0..state.units.len() {
        if state.is_non_skeleton_available(i)
            && now.saturating_sub(state.units[i].last_used_unix) > config.incremental_idle_secs
        {
            state.strip_incremental(paths, i);
        }
    }

    // 7. Size budget: while total > max_total, remove LRU non-skeleton units skipping recent_protect.
    if state.total_bytes > config.max_total_bytes {
        let mut lru: Vec<usize> = (0..state.units.len())
            .filter(|&i| {
                state.is_non_skeleton_available(i)
                    && now.saturating_sub(state.units[i].last_used_unix)
                        > config.recent_protect_secs
            })
            .collect();
        lru.sort_by(|&a, &b| {
            state.units[a]
                .last_used_unix
                .cmp(&state.units[b].last_used_unix)
                .then_with(|| state.units[a].id.cmp(&state.units[b].id))
        });

        for idx in lru {
            if state.total_bytes <= config.max_total_bytes {
                break;
            }
            let full_delete = state.units[idx].owner.is_none();
            state.remove_unit(paths, idx, "budget", full_delete);
        }
    }

    // 8. Disk pressure: if free % < min_free_percent, remove LRU non-skeleton units
    //    ignoring recent_protect.
    if free_disk_percent(&paths.builds_root).is_some_and(|fp| fp < config.min_free_percent) {
        let mut lru: Vec<usize> = (0..state.units.len())
            .filter(|&i| state.is_non_skeleton_available(i))
            .collect();
        lru.sort_by(|&a, &b| {
            state.units[a]
                .last_used_unix
                .cmp(&state.units[b].last_used_unix)
                .then_with(|| state.units[a].id.cmp(&state.units[b].id))
        });

        for idx in lru {
            let Some(fp) = free_disk_percent(&paths.builds_root) else {
                break;
            };
            if fp >= config.min_free_percent {
                break;
            }
            let full_delete = state.units[idx].owner.is_none();
            state.remove_unit(paths, idx, "pressure", full_delete);
        }
    }

    // 9. Always flush the log; prune dead index entries if anything was removed.
    if let Err(err) = state.flush_log(paths) {
        eprintln!("cargo-janitor: warning: failed to write log: {err}");
    }
    if !dry_run && state.actions > 0 && index.prune() {
        let _ = index.save(&paths.index_path);
    }

    if dry_run {
        println!(
            "dry-run: would perform {} action(s), {} would be freed",
            state.actions,
            format_bytes(state.freed_bytes)
        );
    } else {
        println!(
            "done: {} action(s), {} freed",
            state.actions,
            format_bytes(state.freed_bytes)
        );
    }

    Ok(())
}

/// Find `<unit>/<profile>/incremental` and `<unit>/<triple>/<profile>/incremental`
/// without following symlinks.
fn find_incremental_dirs(unit_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let Ok(entries) = fs::read_dir(unit_dir) else {
        return dirs;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let d1 = entry.path();
        let inc1 = d1.join("incremental");
        if fs::symlink_metadata(&inc1).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
            dirs.push(inc1);
        }
        // Also check one level deeper: <unit>/<triple>/<profile>/incremental (for --target builds).
        let Ok(sub_entries) = fs::read_dir(&d1) else {
            continue;
        };
        for sub in sub_entries.flatten() {
            if sub.file_name() == OsStr::new("incremental") {
                continue;
            }
            let Ok(sft) = sub.file_type() else {
                continue;
            };
            if sft.is_symlink() || !sft.is_dir() {
                continue;
            }
            let inc2 = sub.path().join("incremental");
            if fs::symlink_metadata(&inc2).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            {
                dirs.push(inc2);
            }
        }
    }
    dirs.sort();
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::UnitState;
    use std::env;

    fn make_paths(base: &Path) -> Paths {
        let cargo_home = base.join(".cargo");
        let janitor_dir = cargo_home.join("janitor");
        Paths {
            home: Some(base.to_path_buf()),
            cargo_config: cargo_home.join("config.toml"),
            janitor_config: cargo_home.join("janitor.toml"),
            builds_root: janitor_dir.join("builds"),
            index_path: janitor_dir.join("index.tsv"),
            index_stamp_path: janitor_dir.join("index.stamp"),
            log_path: janitor_dir.join("janitor.log"),
            cargo_home,
        }
    }

    #[test]
    fn error_on_one_unit_continues_and_flushes_log() {
        let base = env::temp_dir().join(format!(
            "cj-ut-err-cont-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let paths = make_paths(&base);
        fs::create_dir_all(&paths.builds_root).unwrap();

        // Unit 1 sits OUTSIDE builds_root so safe_clean_unit_keep_skeleton fails with an error.
        let bad_unit = base.join("outside_unit");
        fs::create_dir_all(bad_unit.join("debug")).unwrap();
        fs::write(
            bad_unit.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(bad_unit.join("debug").join("blob.rlib"), b"data").unwrap();

        // Unit 2 sits cleanly inside builds_root and should still be removed and logged.
        let good_unit = paths.builds_root.join("bb").join("goodunit00000001");
        fs::create_dir_all(good_unit.join("debug")).unwrap();
        fs::write(
            good_unit.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(good_unit.join("debug").join(".cargo-build-lock"), "").unwrap();
        fs::write(good_unit.join("debug").join("blob.rlib"), b"123456").unwrap();

        let units = vec![
            BuildUnit {
                id: "outside".into(),
                path: bad_unit.clone(),
                bytes: 100,
                last_used_unix: 1,
                busy: false,
                is_skeleton: false,
                owner: None,
                state: UnitState::Idle,
            },
            BuildUnit {
                id: "bb/goodunit00000001".into(),
                path: good_unit.clone(),
                bytes: 100,
                last_used_unix: 1,
                busy: false,
                is_skeleton: false,
                owner: None,
                state: UnitState::Idle,
            },
        ];

        let mut state = CleanupState::new(units, false, now_unix());
        assert!(!state.remove_unit(&paths, 0, "idle", true));
        assert!(
            bad_unit.join("CACHEDIR.TAG").exists(),
            "failed unit tag must remain"
        );
        assert!(state.remove_unit(&paths, 1, "idle", true));
        assert!(!good_unit.exists(), "second unit must still be removed");
        assert!(
            !paths.builds_root.join("bb").exists(),
            "empty bucket dir should be removed"
        );

        state.flush_log(&paths).unwrap();
        let log = fs::read_to_string(&paths.log_path).unwrap();
        assert!(
            log.contains("goodunit00000001"),
            "log must be flushed: {log}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn live_owned_unit_leaves_skeleton_until_orphaned() {
        let base =
            env::temp_dir().join(format!("cj-ut-skel-{}-{}", std::process::id(), now_unix()));
        let paths = make_paths(&base);
        let ws = base.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();

        let unit = paths.builds_root.join("aa").join("liveunit00000001");
        fs::create_dir_all(unit.join("debug").join("deps")).unwrap();
        fs::write(
            unit.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(unit.join("debug").join(".cargo-build-lock"), "").unwrap();
        fs::write(unit.join("debug").join("deps").join("x.rlib"), b"payload").unwrap();

        let mut index = Index::default();
        index.upsert(unit.clone(), ws.clone(), now_unix());

        let cfg = JanitorConfig::defaults(None);
        let units = scan_units(&paths.builds_root, &index, &cfg, now_unix()).unwrap();
        let mut state = CleanupState::new(units, false, now_unix());

        // Live-owned unit -> keep skeleton (full_delete = false).
        assert!(state.remove_unit(&paths, 0, "idle", false));
        assert!(unit.join("CACHEDIR.TAG").exists());
        assert!(unit.join("debug").join(".cargo-build-lock").exists());
        assert!(!unit.join("debug").join("deps").exists());

        // Re-scan: now recognized as Empty skeleton.
        let units2 = scan_units(&paths.builds_root, &index, &cfg, now_unix()).unwrap();
        assert_eq!(units2.len(), 1);
        assert!(units2[0].is_skeleton);
        assert_eq!(units2[0].state, UnitState::Empty);

        // Delete workspace -> now orphan -> removed completely including empty bucket dir.
        fs::remove_dir_all(&ws).unwrap();
        let units3 = scan_units(&paths.builds_root, &index, &cfg, now_unix()).unwrap();
        assert_eq!(units3[0].state, UnitState::Orphan);
        let mut state3 = CleanupState::new(units3, false, now_unix());
        assert!(state3.remove_unit(&paths, 0, "orphan", true));
        assert!(!unit.exists());
        assert!(!paths.builds_root.join("aa").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn finds_target_triple_incremental_dirs() {
        let base = env::temp_dir().join(format!("cj-ut-inc-{}-{}", std::process::id(), now_unix()));
        let unit = base.join("unit");
        let inc1 = unit.join("debug").join("incremental");
        let inc2 = unit
            .join("x86_64-unknown-linux-gnu")
            .join("release")
            .join("incremental");
        fs::create_dir_all(&inc1).unwrap();
        fs::create_dir_all(&inc2).unwrap();

        let found = find_incremental_dirs(&unit);
        assert_eq!(found, vec![inc1, inc2]);

        let _ = fs::remove_dir_all(&base);
    }
}
