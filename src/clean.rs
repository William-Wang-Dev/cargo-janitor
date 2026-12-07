use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::config::JanitorConfig;
use crate::scan::{BuildUnit, Index, UnitLocks, is_valid_unit_dir, scan_units, try_lock_unit};
use crate::util::{
    Error, Paths, check_safe_janitor_file_write, dir_regular_file_size, format_bytes,
    free_disk_percent, now_unix, path_to_slash_id, remove_empty_bucket_dir,
    safe_clean_unit_keep_skeleton, safe_finish_remove_unit_skeleton, safe_remove_dir_all,
};

struct CleanupState {
    units: Vec<BuildUnit>,
    removed: Vec<bool>,
    failed: Vec<bool>,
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
            failed: vec![false; n],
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
        !self.removed[idx] && !self.failed[idx] && !self.units[idx].busy
    }

    fn is_non_skeleton_available(&self, idx: usize) -> bool {
        self.is_available(idx) && !self.units[idx].is_skeleton
    }

    fn record_partial_freed(
        &mut self,
        idx: usize,
        was_skeleton: bool,
        action: &str,
        target_path: &Path,
        freed: u64,
    ) {
        self.log_lines.push(format!(
            "{}\t{action}\t{}\t{freed}\n",
            self.now,
            target_path.display()
        ));
        self.units[idx].bytes = self.units[idx].bytes.saturating_sub(freed);
        if !was_skeleton {
            self.total_bytes = self.total_bytes.saturating_sub(freed);
        }
        self.freed_bytes = self.freed_bytes.saturating_add(freed);
        self.actions += 1;
    }

    fn remove_unit(&mut self, paths: &Paths, idx: usize, reason: &str, full_delete: bool) -> bool {
        self.remove_unit_with(
            paths,
            idx,
            reason,
            full_delete,
            |builds_root, unit_path, full, locks, freed| {
                // Phase 1: remove all build artifacts while keeping CACHEDIR.TAG and lock files intact.
                safe_clean_unit_keep_skeleton(builds_root, unit_path, freed)?;
                if full {
                    // On Windows, mandatory locks prevent deleting the lock file while open,
                    // so drop locks only after all non-lock files are gone. On Unix, hold
                    // locks across the entire deletion.
                    #[cfg(windows)]
                    drop(locks);

                    safe_finish_remove_unit_skeleton(builds_root, unit_path, freed)?;

                    #[cfg(not(windows))]
                    drop(locks);

                    remove_empty_bucket_dir(builds_root, unit_path);
                } else {
                    drop(locks);
                }
                Ok(())
            },
        )
    }

    fn remove_unit_with<F>(
        &mut self,
        paths: &Paths,
        idx: usize,
        reason: &str,
        full_delete: bool,
        cleaner: F,
    ) -> bool
    where
        F: FnOnce(&Path, &Path, bool, UnitLocks, &mut u64) -> Result<(), Error>,
    {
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

        let removed_bytes = if self.dry_run {
            drop(locks);
            println!(
                "would remove ({reason}): {unit_id} ({})",
                format_bytes(bytes)
            );
            bytes
        } else {
            let mut freed = 0u64;
            if let Err(err) = cleaner(
                &paths.builds_root,
                &unit_path,
                full_delete,
                locks,
                &mut freed,
            ) {
                println!("skip (error: {err}) {unit_id}");
                self.failed[idx] = true;
                if freed > 0 {
                    self.record_partial_freed(
                        idx,
                        was_skeleton,
                        &format!("remove:{reason}"),
                        &unit_path,
                        freed,
                    );
                }
                return false;
            }

            println!("remove ({reason}): {unit_id} ({})", format_bytes(freed));
            self.log_lines.push(format!(
                "{}\tremove:{reason}\t{}\t{freed}\n",
                self.now,
                unit_path.display()
            ));
            freed
        };

        self.removed[idx] = true;
        if !was_skeleton {
            self.total_bytes = self.total_bytes.saturating_sub(bytes);
        }
        self.freed_bytes = self.freed_bytes.saturating_add(removed_bytes);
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
            let rel_display = inc_dir
                .strip_prefix(&unit_path)
                .map(|r| format!("{unit_id}/{}", path_to_slash_id(r)))
                .unwrap_or_else(|_| inc_dir.to_string_lossy().into_owned());

            let removed_bytes = if self.dry_run {
                let bytes = dir_regular_file_size(&inc_dir);
                println!(
                    "would strip (incremental): {rel_display} ({})",
                    format_bytes(bytes)
                );
                bytes
            } else {
                let mut freed = 0u64;
                if let Err(err) = safe_remove_dir_all(&paths.builds_root, &inc_dir, &mut freed) {
                    println!("skip (error: {err}) {rel_display}");
                    if freed > 0 {
                        self.record_partial_freed(idx, false, "strip:incremental", &inc_dir, freed);
                    }
                    continue;
                }
                println!(
                    "strip (incremental): {rel_display} ({})",
                    format_bytes(freed)
                );
                self.log_lines.push(format!(
                    "{}\tstrip:incremental\t{}\t{freed}\n",
                    self.now,
                    inc_dir.display()
                ));
                freed
            };

            self.units[idx].bytes = self.units[idx].bytes.saturating_sub(removed_bytes);
            self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
            self.freed_bytes = self.freed_bytes.saturating_add(removed_bytes);
            self.actions += 1;
        }

        drop(locks);
    }

    fn flush_log(&self, paths: &Paths) -> Result<(), Error> {
        if self.dry_run || self.log_lines.is_empty() {
            return Ok(());
        }
        if !check_safe_janitor_file_write(&paths.log_path) {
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
    let state = execute_cleanup_rules(paths, &config, units, dry_run, now, free_disk_percent);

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

fn execute_cleanup_rules<F>(
    paths: &Paths,
    config: &JanitorConfig,
    units: Vec<BuildUnit>,
    dry_run: bool,
    now: u64,
    mut free_pct: F,
) -> CleanupState
where
    F: FnMut(&Path) -> Option<f64>,
{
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
    //    Non-skeleton units always keep a skeleton (CACHEDIR.TAG + lock files) so a waiting
    //    cargo process stays visible, regardless of whether the owner is known.
    //    Unowned skeletons older than remove_idle are removed completely (with empty bucket dir).
    for i in 0..state.units.len() {
        if state.is_available(i)
            && now.saturating_sub(state.units[i].last_used_unix) > config.remove_idle_secs
        {
            if state.units[i].is_skeleton {
                if state.units[i].owner.is_none() {
                    state.remove_unit(paths, i, "idle", true);
                }
            } else {
                state.remove_unit(paths, i, "idle", false);
            }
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
            state.remove_unit(paths, idx, "budget", false);
        }
    }

    // 8. Disk pressure: if free % < min_free_percent, remove LRU non-skeleton units
    //    ignoring recent_protect.
    if free_pct(&paths.builds_root).is_some_and(|fp| fp < config.min_free_percent) {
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
            let Some(fp) = free_pct(&paths.builds_root) else {
                break;
            };
            if fp >= config.min_free_percent {
                break;
            }
            state.remove_unit(paths, idx, "pressure", false);
        }
    }

    state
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

    fn create_test_unit(unit_dir: &Path, payload: &[u8]) {
        fs::create_dir_all(unit_dir.join("debug").join("deps")).unwrap();
        fs::write(
            unit_dir.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(unit_dir.join("debug").join(".cargo-build-lock"), "").unwrap();
        fs::write(
            unit_dir.join("debug").join("deps").join("blob.rlib"),
            payload,
        )
        .unwrap();
    }

    #[test]
    fn non_orphan_unowned_removals_keep_skeleton() {
        let base = env::temp_dir().join(format!(
            "cj-ut-unowned-skel-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let paths = make_paths(&base);
        let now = 10_000_000u64;

        let u_idle = paths.builds_root.join("a1").join("idle000000000001");
        let u_budget = paths.builds_root.join("a2").join("budget0000000002");
        let u_pressure = paths.builds_root.join("a3").join("pressure00000003");
        create_test_unit(&u_idle, &[1u8; 200]);
        create_test_unit(&u_budget, &[2u8; 200]);
        create_test_unit(&u_pressure, &[3u8; 200]);

        let units = vec![
            BuildUnit {
                id: "a1/idle000000000001".into(),
                path: u_idle.clone(),
                bytes: 243,
                last_used_unix: now - 8 * 86_400,
                busy: false,
                is_skeleton: false,
                owner: None,
                state: UnitState::Idle,
            },
            BuildUnit {
                id: "a2/budget0000000002".into(),
                path: u_budget.clone(),
                bytes: 243,
                last_used_unix: now - 7200,
                busy: false,
                is_skeleton: false,
                owner: None,
                state: UnitState::Ok,
            },
            BuildUnit {
                id: "a3/pressure00000003".into(),
                path: u_pressure.clone(),
                bytes: 243,
                last_used_unix: now - 60,
                busy: false,
                is_skeleton: false,
                owner: None,
                state: UnitState::Ok,
            },
        ];

        let mut cfg = JanitorConfig::defaults(None);
        cfg.max_total_bytes = 300; // forces budget removal of u_budget (while u_pressure is recent-protected)
        cfg.min_free_percent = 10.0; // forces pressure removal of u_pressure

        let mut pressure_checks = 0usize;
        let state = execute_cleanup_rules(&paths, &cfg, units, false, now, |_| {
            pressure_checks += 1;
            if pressure_checks <= 2 {
                Some(1.0)
            } else {
                Some(20.0)
            }
        });

        assert_eq!(state.actions, 3);
        assert_eq!(state.freed_bytes, 600);
        for (label, unit) in [
            ("idle", &u_idle),
            ("budget", &u_budget),
            ("pressure", &u_pressure),
        ] {
            assert!(
                unit.join("CACHEDIR.TAG").exists(),
                "{label} must keep CACHEDIR.TAG"
            );
            assert!(
                unit.join("debug").join(".cargo-build-lock").exists(),
                "{label} must keep .cargo-build-lock"
            );
            assert!(
                !unit.join("debug").join("deps").exists(),
                "{label} must delete build artifacts"
            );
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unowned_idle_skeletons_removed_unless_busy_or_fresh_or_owned() {
        use std::fs::File;

        let base = env::temp_dir().join(format!(
            "cj-ut-skel-gc-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let paths = make_paths(&base);
        let now = 10_000_000u64;

        let ws = base.join("live_ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("Cargo.toml"), "[package]\nname = \"live\"\n").unwrap();

        let make_skel = |bucket: &str, name: &str| {
            let p = paths.builds_root.join(bucket).join(name);
            fs::create_dir_all(p.join("debug")).unwrap();
            fs::write(
                p.join("CACHEDIR.TAG"),
                "Signature: 8a477f597d28d172789f06886806bc55",
            )
            .unwrap();
            fs::write(p.join("debug").join(".cargo-build-lock"), "").unwrap();
            p
        };

        let s_old_unowned = make_skel("s1", "oldunowned000001");
        let s_old_busy = make_skel("s2", "oldbusy000000002");
        let s_fresh_unowned = make_skel("s3", "freshunowned0003");
        let s_old_owned = make_skel("s4", "oldowned00000004");

        let lock_file = File::options()
            .read(true)
            .write(true)
            .open(s_old_busy.join("debug").join(".cargo-build-lock"))
            .unwrap();
        lock_file.lock().unwrap();

        let units = vec![
            BuildUnit {
                id: "s1/oldunowned000001".into(),
                path: s_old_unowned.clone(),
                bytes: 43,
                last_used_unix: now - 8 * 86_400,
                busy: false,
                is_skeleton: true,
                owner: None,
                state: UnitState::Empty,
            },
            BuildUnit {
                id: "s2/oldbusy000000002".into(),
                path: s_old_busy.clone(),
                bytes: 43,
                last_used_unix: now - 8 * 86_400,
                busy: true,
                is_skeleton: true,
                owner: None,
                state: UnitState::Busy,
            },
            BuildUnit {
                id: "s3/freshunowned0003".into(),
                path: s_fresh_unowned.clone(),
                bytes: 43,
                last_used_unix: now - 60,
                busy: false,
                is_skeleton: true,
                owner: None,
                state: UnitState::Empty,
            },
            BuildUnit {
                id: "s4/oldowned00000004".into(),
                path: s_old_owned.clone(),
                bytes: 43,
                last_used_unix: now - 8 * 86_400,
                busy: false,
                is_skeleton: true,
                owner: Some(ws),
                state: UnitState::Empty,
            },
        ];

        let cfg = JanitorConfig::defaults(None);
        let state = execute_cleanup_rules(&paths, &cfg, units, false, now, |_| Some(50.0));

        assert!(!s_old_unowned.exists(), "old unowned skeleton removed");
        assert!(
            !paths.builds_root.join("s1").exists(),
            "empty bucket dir removed"
        );
        assert!(s_old_busy.exists(), "busy skeleton must stay");
        assert!(s_fresh_unowned.exists(), "fresh skeleton must stay");
        assert!(s_old_owned.exists(), "live-owned skeleton must stay");
        assert_eq!(state.actions, 1);
        assert_eq!(state.freed_bytes, 43);

        drop(lock_file);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn partial_removal_failure_logs_and_counts_freed_bytes() {
        let base = env::temp_dir().join(format!(
            "cj-ut-partial-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let paths = make_paths(&base);
        let unit = paths.builds_root.join("p1").join("partial000000001");
        create_test_unit(&unit, &[7u8; 512]);
        let extra = unit.join("debug").join("deps").join("other.rlib");
        fs::write(&extra, [9u8; 1024]).unwrap();

        let units = vec![BuildUnit {
            id: "p1/partial000000001".into(),
            path: unit.clone(),
            bytes: 1579,
            last_used_unix: 1,
            busy: false,
            is_skeleton: false,
            owner: None,
            state: UnitState::Idle,
        }];

        let mut state = CleanupState::new(units, false, 12345);
        let ok = state.remove_unit_with(
            &paths,
            0,
            "idle",
            false,
            |_root, _unit_path, _full, _locks, freed| {
                fs::remove_file(&extra).unwrap();
                *freed += 1024;
                Err(Error::runtime("simulated mid-removal error"))
            },
        );

        assert!(!ok, "failed removal must return false");
        assert!(!state.removed[0]);
        assert_eq!(state.freed_bytes, 1024);
        assert_eq!(state.total_bytes, 1579 - 1024);
        assert_eq!(state.units[0].bytes, 1579 - 1024);
        assert_eq!(state.actions, 1);

        state.flush_log(&paths).unwrap();
        let log = fs::read_to_string(&paths.log_path).unwrap();
        assert!(log.contains("remove:idle"), "log missing action: {log}");
        assert!(
            log.contains("1024"),
            "log missing partial freed bytes: {log}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_janitor_dir_skips_log_write() {
        let base = env::temp_dir().join(format!(
            "cj-ut-symlog-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let paths = make_paths(&base);
        let target = base.join("outside_target");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&paths.cargo_home).unwrap();
        let janitor_dir = paths.cargo_home.join("janitor");
        std::os::unix::fs::symlink(&target, &janitor_dir).unwrap();

        let mut state = CleanupState::new(Vec::new(), false, 12345);
        state.log_lines.push("12345\tremove:idle\t/x\t100\n".into());
        state.flush_log(&paths).unwrap();

        assert!(
            !target.join("janitor.log").exists(),
            "must not write janitor.log through symlinked janitor dir"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
