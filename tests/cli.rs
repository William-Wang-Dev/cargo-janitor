//! Contract tests for cargo-janitor. See DESIGN.md.
//! Every test runs the real binary against a temporary HOME / CARGO_HOME.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const OUR_BUILD_DIR: &str = "{cargo-cache-home}/janitor/builds/{workspace-path-hash}";
const MIB: usize = 1024 * 1024;
const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Env {
    root: PathBuf,
    home: PathBuf,
    cargo_home: PathBuf,
    xdg: PathBuf,
    path_prefix: Option<PathBuf>,
    free_percent: String,
}

impl Env {
    fn new(name: &str) -> Env {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "cj-test-{}-{}-{}-{}",
            name,
            std::process::id(),
            n,
            nanos
        ));
        let home = root.join("home");
        let cargo_home = home.join(".cargo");
        let xdg = home.join(".config");
        fs::create_dir_all(&cargo_home).unwrap();
        fs::create_dir_all(&xdg).unwrap();
        let env = Env {
            root,
            home,
            cargo_home,
            xdg,
            path_prefix: None,
            free_percent: "50".into(),
        };
        // Keep scans inside the sandbox by default.
        fs::create_dir_all(env.root.join("empty")).unwrap();
        env
    }

    fn builds(&self) -> PathBuf {
        self.cargo_home.join("janitor").join("builds")
    }

    fn cargo_config(&self) -> PathBuf {
        self.cargo_home.join("config.toml")
    }

    fn janitor_toml(&self, extra: &str) {
        let scan = self.root.join("empty");
        let text = format!(
            "scan_roots = [{:?}]\nscan_depth = 3\n{}\n",
            scan.to_string_lossy(),
            extra
        );
        fs::write(self.cargo_home.join("janitor.toml"), text).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cargo-janitor"));
        cmd.args(args)
            .current_dir(&self.root)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("CARGO_HOME", &self.cargo_home)
            .env("XDG_CONFIG_HOME", &self.xdg)
            .env("CARGO", env!("CARGO"))
            .env("RUSTUP_HOME", real_rustup_home())
            .env("CARGO_JANITOR_FREE_PERCENT", &self.free_percent)
            .env_remove("SCCACHE_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env_remove("CARGO_TARGET_DIR");
        if let Some(prefix) = &self.path_prefix {
            let old = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![prefix.clone()];
            paths.extend(std::env::split_paths(&old));
            cmd.env("PATH", std::env::join_paths(paths).unwrap());
        }
        cmd.output().expect("failed to run cargo-janitor")
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(
            out.status.success(),
            "cargo-janitor {:?} failed: {:?}\nstdout:\n{}\nstderr:\n{}",
            args,
            out.status,
            stdout,
            stderr
        );
        format!("{}{}", stdout, stderr)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn real_rustup_home() -> PathBuf {
    if let Some(p) = std::env::var_os("RUSTUP_HOME") {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .unwrap_or_default();
    PathBuf::from(home).join(".rustup")
}

fn ago(secs: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(secs)
}

fn write_file(path: &Path, bytes: usize, mtime: SystemTime) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = File::create(path).unwrap();
    f.write_all(&vec![0u8; bytes]).unwrap();
    f.set_modified(mtime).unwrap();
}

/// Create a fake build unit at `dir` with `bytes` in deps and 1 KiB in incremental,
/// all regular files aged `age_secs`.
fn make_unit_at(dir: &Path, bytes: usize, age_secs: u64) {
    let t = ago(age_secs);
    write_file(&dir.join("CACHEDIR.TAG"), 43, t);
    write_file(&dir.join("debug").join(".cargo-build-lock"), 0, t);
    write_file(&dir.join("debug").join("deps").join("blob.rlib"), bytes, t);
    write_file(
        &dir.join("debug")
            .join("incremental")
            .join("demo-x")
            .join("obj.o"),
        1024,
        t,
    );
}

fn make_unit(env: &Env, id: &str, bytes: usize, age_secs: u64) -> PathBuf {
    let dir = env.builds().join(id);
    make_unit_at(&dir, bytes, age_secs);
    dir
}

/// A removed unit is either gone or a skeleton: only CACHEDIR.TAG and lock files left.
fn assert_removed(unit: &Path, why: &str) {
    if !unit.exists() {
        return;
    }
    let mut stack = vec![unit.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let ft = e.file_type().unwrap();
            let name = e.file_name().to_string_lossy().to_string();
            if ft.is_dir() {
                stack.push(e.path());
            } else {
                assert!(
                    name == "CACHEDIR.TAG" || name == ".cargo-build-lock" || name == ".cargo-lock",
                    "{}: unexpected leftover {:?}",
                    why,
                    e.path()
                );
            }
        }
    }
}

fn json_number(json: &str, key: &str) -> u64 {
    let pat = format!("\"{}\":", key);
    let i = json
        .find(&pat)
        .unwrap_or_else(|| panic!("no {} in {}", key, json))
        + pat.len();
    let digits: String = json[i..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits
        .parse()
        .unwrap_or_else(|_| panic!("bad number for {} in {}", key, json))
}

fn json_string(json: &str, key: &str) -> String {
    let pat = format!("\"{}\":", key);
    let i = json
        .find(&pat)
        .unwrap_or_else(|| panic!("no {} in {}", key, json))
        + pat.len();
    let rest = json[i..].trim_start();
    assert!(rest.starts_with('"'), "{} is not a string", key);
    let mut out = String::new();
    let mut chars = rest[1..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next().unwrap() {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    out
}

fn make_workspace(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"proj\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(dir.join("src").join("main.rs"), "fn main() {}\n").unwrap();
}

fn cargo_build_directory(env: &Env, ws: &Path) -> PathBuf {
    let out = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--offline",
        ])
        .current_dir(ws)
        .env("HOME", &env.home)
        .env("CARGO_HOME", &env.cargo_home)
        .env("RUSTUP_HOME", real_rustup_home())
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    PathBuf::from(json_string(
        &String::from_utf8_lossy(&out.stdout),
        "build_directory",
    ))
}

// ---------------------------------------------------------------- basics

#[test]
fn version_and_cargo_subcommand_form() {
    let env = Env::new("version");
    let a = env.ok(&["--version"]);
    assert!(a.starts_with("cargo-janitor 0.1.0"), "got: {}", a);
    let b = env.ok(&["janitor", "--version"]);
    assert!(b.starts_with("cargo-janitor 0.1.0"), "got: {}", b);
}

#[test]
fn help_lists_commands_and_bad_command_is_usage_error() {
    let env = Env::new("help");
    let h = env.ok(&[]);
    for word in ["init", "status", "run", "service"] {
        assert!(h.contains(word), "help misses {}: {}", word, h);
    }
    let out = env.run(&["definitely-not-a-command"]);
    assert_eq!(out.status.code(), Some(2));
}

// ---------------------------------------------------------------- init

#[test]
fn init_fresh_creates_configs() {
    let env = Env::new("init-fresh");
    env.ok(&["init", "--no-sccache"]);
    let cfg = fs::read_to_string(env.cargo_config()).unwrap();
    assert!(cfg.contains("[build]"), "{}", cfg);
    assert!(
        cfg.contains(&format!("build-dir = \"{}\"", OUR_BUILD_DIR)),
        "{}",
        cfg
    );
    assert!(!cfg.contains("rustc-wrapper"), "{}", cfg);
    let jt = fs::read_to_string(env.cargo_home.join("janitor.toml")).unwrap();
    assert!(jt.contains("max_total"), "{}", jt);
    assert!(env.builds().is_dir());
    let backups = fs::read_dir(&env.cargo_home)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("bak-janitor")
        })
        .count();
    assert_eq!(backups, 0);
}

#[test]
fn init_preserves_existing_config_and_is_idempotent() {
    let env = Env::new("init-keep");
    let original =
        "# my comment\n[alias]\nb = \"build\"\n\n[build]\njobs = 4\n\n[net]\nretry = 3\n";
    fs::write(env.cargo_config(), original).unwrap();
    env.ok(&["init", "--no-sccache"]);
    let cfg = fs::read_to_string(env.cargo_config()).unwrap();
    let ours = format!("build-dir = \"{}\"", OUR_BUILD_DIR);
    let pos = |s: &str| {
        cfg.find(s)
            .unwrap_or_else(|| panic!("missing {:?} in\n{}", s, cfg))
    };
    assert!(pos("# my comment") < pos("[alias]"));
    assert!(pos("[alias]") < pos("b = \"build\""));
    assert!(pos("[build]") < pos(&ours), "{}", cfg);
    assert!(pos(&ours) < pos("[net]"), "{}", cfg);
    assert!(pos("jobs = 4") < pos("[net]"));
    assert!(pos("[net]") < pos("retry = 3"));
    assert_eq!(cfg.matches("[build]").count(), 1, "{}", cfg);

    let backups: Vec<PathBuf> = fs::read_dir(&env.cargo_home)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains("config.toml.bak-janitor-"))
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read_to_string(&backups[0]).unwrap(), original);

    let again = env.ok(&["init", "--no-sccache"]);
    assert!(again.contains("already"), "{}", again);
    assert_eq!(fs::read_to_string(env.cargo_config()).unwrap(), cfg);
    let backups2 = fs::read_dir(&env.cargo_home)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("bak-janitor")
        })
        .count();
    assert_eq!(backups2, 1);
}

#[test]
fn init_config_is_understood_by_real_cargo() {
    let env = Env::new("init-cargo");
    env.ok(&["init", "--no-sccache"]);
    let ws = env.root.join("ws").join("proj");
    make_workspace(&ws);
    let bd = cargo_build_directory(&env, &ws);
    assert!(
        bd.starts_with(env.builds()),
        "build_directory {:?} not under {:?}",
        bd,
        env.builds()
    );
}

#[test]
fn init_dry_run_writes_nothing() {
    let env = Env::new("init-dry");
    let original = "[build]\njobs = 2\n";
    fs::write(env.cargo_config(), original).unwrap();
    let out = env.ok(&["init", "--dry-run", "--no-sccache"]);
    assert!(out.contains("build-dir"), "{}", out);
    assert_eq!(fs::read_to_string(env.cargo_config()).unwrap(), original);
    assert!(!env.cargo_home.join("janitor.toml").exists());
    let n = fs::read_dir(&env.cargo_home).unwrap().count();
    assert_eq!(n, 1, "dry run created files");
}

#[test]
fn init_keeps_foreign_build_dir_unless_forced() {
    let env = Env::new("init-foreign");
    fs::write(
        env.cargo_config(),
        "[build]\nbuild-dir = \"/somewhere/else\"\n",
    )
    .unwrap();
    let out = env.ok(&["init", "--no-sccache"]);
    assert!(out.contains("build-dir"), "expected a warning: {}", out);
    let cfg = fs::read_to_string(env.cargo_config()).unwrap();
    assert!(cfg.contains("/somewhere/else"), "{}", cfg);
    assert!(!cfg.contains(OUR_BUILD_DIR), "{}", cfg);

    env.ok(&["init", "--no-sccache", "--force"]);
    let cfg = fs::read_to_string(env.cargo_config()).unwrap();
    assert!(!cfg.contains("/somewhere/else"), "{}", cfg);
    assert!(cfg.contains(OUR_BUILD_DIR), "{}", cfg);
    assert_eq!(cfg.matches("build-dir").count(), 1, "{}", cfg);
}

#[cfg(unix)]
#[test]
fn init_adds_sccache_wrapper_when_available() {
    use std::os::unix::fs::PermissionsExt;
    let mut env = Env::new("init-sccache");
    let bin = env.root.join("fakebin");
    fs::create_dir_all(&bin).unwrap();
    let s = bin.join("sccache");
    fs::write(&s, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&s, fs::Permissions::from_mode(0o755)).unwrap();
    env.path_prefix = Some(bin);

    env.ok(&["init"]);
    let cfg = fs::read_to_string(env.cargo_config()).unwrap();
    assert!(cfg.contains("rustc-wrapper = \"sccache\""), "{}", cfg);

    // --no-sccache, and an existing wrapper, are respected.
    let env2 = {
        let mut e = Env::new("init-sccache2");
        e.path_prefix = env.path_prefix.clone();
        e
    };
    fs::write(env2.cargo_config(), "[build]\nrustc-wrapper = \"foo\"\n").unwrap();
    env2.ok(&["init"]);
    let cfg2 = fs::read_to_string(env2.cargo_config()).unwrap();
    assert!(cfg2.contains("rustc-wrapper = \"foo\""), "{}", cfg2);
    assert!(!cfg2.contains("\"sccache\""), "{}", cfg2);

    let env3 = {
        let mut e = Env::new("init-sccache3");
        e.path_prefix = env.path_prefix.clone();
        e
    };
    env3.ok(&["init", "--no-sccache"]);
    let cfg3 = fs::read_to_string(env3.cargo_config()).unwrap();
    assert!(!cfg3.contains("rustc-wrapper"), "{}", cfg3);
}

// ---------------------------------------------------------------- status

#[test]
fn status_reports_units_and_deletes_nothing() {
    let env = Env::new("status");
    env.janitor_toml("");
    let small = make_unit(&env, "aa/aaaa000000000a", MIB, 60);
    let big = make_unit(&env, "bb/bbbb000000000b", 3 * MIB, 2 * DAY);

    let json = env.ok(&["status", "--json"]);
    assert!(json.contains("\"units\""), "{}", json);
    assert!(json.contains("aa/aaaa000000000a"), "{}", json);
    assert!(json.contains("bb/bbbb000000000b"), "{}", json);
    let total = json_number(&json, "total_bytes");
    assert!(total >= (4 * MIB) as u64, "total {} too small", total);
    assert!(total < (5 * MIB) as u64, "total {} too big", total);
    assert!(
        json.contains("\"idle\""),
        "2-day-old unit should be idle: {}",
        json
    );

    let text = env.ok(&["status"]);
    let i_big = text.find("bb/bbbb000000000b").expect("big unit missing");
    let i_small = text.find("aa/aaaa000000000a").expect("small unit missing");
    assert!(i_big < i_small, "biggest first expected:\n{}", text);

    assert!(small.join("debug/incremental").exists());
    assert!(big.join("debug/incremental").exists());
}

// ---------------------------------------------------------------- run

#[test]
fn run_applies_age_rules() {
    let env = Env::new("run-age");
    env.janitor_toml("");
    let fresh = make_unit(&env, "aa/fresh00000000a", MIB, 60);
    let stale = make_unit(&env, "bb/stale00000000b", MIB, 2 * DAY);
    let old = make_unit(&env, "cc/old0000000000c", MIB, 8 * DAY);

    let out = env.ok(&["run"]);
    assert!(out.contains("freed"), "{}", out);
    assert_removed(&old, "8-day-old unit should be removed");
    assert!(
        stale.join("debug/deps/blob.rlib").exists(),
        "stale unit kept"
    );
    assert!(
        !stale.join("debug/incremental").exists(),
        "stale incremental should be stripped"
    );
    assert!(fresh.join("debug/incremental/demo-x/obj.o").exists());
    assert!(fresh.join("debug/deps/blob.rlib").exists());

    let log = fs::read_to_string(env.cargo_home.join("janitor").join("janitor.log")).unwrap();
    assert!(log.contains("old0000000000c"), "log: {}", log);
}

#[test]
fn run_dry_run_deletes_nothing() {
    let env = Env::new("run-dry");
    env.janitor_toml("");
    let stale = make_unit(&env, "bb/stale00000000b", MIB, 2 * DAY);
    let old = make_unit(&env, "cc/old0000000000c", MIB, 8 * DAY);
    let out = env.ok(&["run", "--dry-run"]);
    assert!(out.contains("would"), "{}", out);
    assert!(old.join("debug/deps/blob.rlib").exists());
    assert!(stale.join("debug/incremental/demo-x/obj.o").exists());
}

#[test]
fn run_enforces_size_budget_lru_with_recent_protection() {
    let env = Env::new("run-budget");
    env.janitor_toml(
        "max_total = \"5MiB\"\nremove_idle = \"30d\"\nincremental_idle = \"30d\"\nrecent_protect = \"1h\"",
    );
    let u1 = make_unit(&env, "a1/oldest0000000a", 3 * MIB, 3 * HOUR);
    let u2 = make_unit(&env, "a2/middle0000000a", 3 * MIB, 2 * HOUR);
    let u3 = make_unit(&env, "a3/newest0000000a", 3 * MIB, 600);
    env.ok(&["run"]);
    assert_removed(&u1, "oldest should go first");
    assert_removed(&u2, "still over budget, middle should go");
    assert!(u3.exists(), "recently used unit is protected by size rule");
}

#[test]
fn run_budget_stops_once_under_limit() {
    let env = Env::new("run-budget2");
    env.janitor_toml(
        "max_total = \"7MiB\"\nremove_idle = \"30d\"\nincremental_idle = \"30d\"\nrecent_protect = \"1h\"",
    );
    let u1 = make_unit(&env, "a1/oldest0000000a", 3 * MIB, 3 * HOUR);
    let u2 = make_unit(&env, "a2/middle0000000a", 3 * MIB, 2 * HOUR);
    let u3 = make_unit(&env, "a3/newest0000000a", 3 * MIB, 600);
    env.ok(&["run"]);
    assert_removed(&u1, "oldest should go");
    assert!(u2.exists(), "6 MiB fits in 7 MiB, middle must stay");
    assert!(u3.exists());
}

#[test]
fn busy_unit_is_never_touched() {
    let env = Env::new("busy");
    env.janitor_toml("");
    let unit = make_unit(&env, "dd/busy000000000d", MIB, 9 * DAY);
    let lock = File::options()
        .read(true)
        .write(true)
        .open(unit.join("debug/.cargo-build-lock"))
        .unwrap();
    lock.lock().unwrap();

    let json = env.ok(&["status", "--json"]);
    assert!(json.contains("\"busy\""), "{}", json);
    env.ok(&["run"]);
    assert!(
        unit.join("debug/deps/blob.rlib").exists(),
        "busy unit deleted"
    );
    assert!(
        unit.join("debug/incremental").exists(),
        "busy unit stripped"
    );

    drop(lock);
    // Another test may briefly hold a forked copy of our lock fd (fork before
    // exec), so retry a few times.
    for _ in 0..10 {
        env.ok(&["run"]);
        if !unit.join("debug/deps/blob.rlib").exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    assert_removed(&unit, "unit should go once the lock is released");
}

#[test]
fn disk_pressure_removes_lru_units_except_busy() {
    let mut env = Env::new("pressure");
    env.free_percent = "1".into();
    env.janitor_toml("min_free_percent = 5");
    let a = make_unit(&env, "e1/fresh00000000e", MIB, 60);
    let b = make_unit(&env, "e2/fresh00000000f", MIB, 120);
    let c = make_unit(&env, "e3/busy000000000e", MIB, 30);
    let lock = File::options()
        .read(true)
        .write(true)
        .open(c.join("debug/.cargo-build-lock"))
        .unwrap();
    lock.lock().unwrap();
    env.ok(&["run"]);
    assert_removed(&a, "pressure a");
    assert_removed(&b, "pressure b");
    assert!(c.join("debug/deps/blob.rlib").exists());
    drop(lock);
}

#[test]
fn orphan_unit_of_deleted_workspace_is_removed() {
    let env = Env::new("orphan");
    env.ok(&["init", "--no-sccache"]);
    let ws_root = env.root.join("ws");
    let ws = ws_root.join("proj");
    make_workspace(&ws);
    fs::write(
        env.cargo_home.join("janitor.toml"),
        format!(
            "scan_roots = [{:?}]\nscan_depth = 3\n",
            ws_root.to_string_lossy()
        ),
    )
    .unwrap();
    let bd = cargo_build_directory(&env, &ws);
    make_unit_at(&bd, MIB, 60);
    let stranger = make_unit(&env, "ff/stranger00000f", MIB, 60);

    let json = env.ok(&["status", "--json"]);
    assert!(
        json.contains(&*ws.to_string_lossy()) || json.contains("proj"),
        "owner should be discovered: {}",
        json
    );
    env.ok(&["run"]);
    assert!(bd.exists(), "live workspace unit must stay");

    fs::remove_dir_all(&ws).unwrap();
    let json = env.ok(&["status", "--json"]);
    assert!(json.contains("\"orphan\""), "{}", json);
    env.ok(&["run"]);
    assert!(!bd.exists(), "orphan unit should be removed");
    assert!(stranger.exists(), "unknown-owner fresh unit must stay");
}

#[test]
fn never_touches_non_units_or_symlink_targets() {
    let env = Env::new("safety");
    env.janitor_toml("");
    let junk = env.builds().join("zz").join("notaunit");
    write_file(&junk.join("file.bin"), 1000, ago(30 * DAY));

    let outside = env.root.join("outside");
    make_unit_at(&outside, MIB, 30 * DAY);
    #[cfg(unix)]
    {
        fs::create_dir_all(env.builds().join("yy")).unwrap();
        std::os::unix::fs::symlink(&outside, env.builds().join("yy").join("linkunit0000000"))
            .unwrap();
    }
    env.ok(&["run"]);
    assert!(
        junk.join("file.bin").exists(),
        "dir without CACHEDIR.TAG deleted"
    );
    assert!(
        outside.join("debug/deps/blob.rlib").exists(),
        "symlink target deleted"
    );
    assert!(
        outside.join("debug/incremental").exists(),
        "symlink target stripped"
    );
}

// ---------------------------------------------------------------- service

#[cfg(target_os = "linux")]
#[test]
fn service_install_and_uninstall_systemd_files() {
    let env = Env::new("service");
    let dir = env.xdg.join("systemd").join("user");
    let svc = dir.join("cargo-janitor.service");
    let tmr = dir.join("cargo-janitor.timer");

    let dry = env.ok(&["service", "install", "--dry-run", "--no-enable"]);
    assert!(dry.contains("OnUnitActiveSec"), "{}", dry);
    assert!(!svc.exists() && !tmr.exists(), "dry run wrote files");

    env.ok(&["service", "install", "--no-enable"]);
    let s = fs::read_to_string(&svc).unwrap();
    let t = fs::read_to_string(&tmr).unwrap();
    assert!(s.contains("Type=oneshot"), "{}", s);
    let exec = s
        .lines()
        .find(|l| l.starts_with("ExecStart="))
        .expect("ExecStart");
    assert!(exec.ends_with(" run"), "{}", exec);
    assert!(exec.contains("cargo-janitor"), "{}", exec);
    assert!(
        s.contains(&*env.cargo_home.to_string_lossy()),
        "CARGO_HOME not passed: {}",
        s
    );
    assert!(t.contains("OnUnitActiveSec=15min"), "{}", t);
    assert!(t.contains("WantedBy=timers.target"), "{}", t);

    env.ok(&["service", "uninstall", "--no-enable"]);
    assert!(!svc.exists() && !tmr.exists());
}

#[test]
fn unowned_skeletons_are_removed_after_remove_idle() {
    let env = Env::new("skeleton");
    env.janitor_toml("");
    let t_old = ago(8 * DAY);
    let old = env.builds().join("s1").join("oldskel00000000s");
    write_file(&old.join("CACHEDIR.TAG"), 43, t_old);
    write_file(&old.join("debug").join(".cargo-build-lock"), 0, t_old);
    let fresh = env.builds().join("s2").join("newskel00000000s");
    write_file(&fresh.join("CACHEDIR.TAG"), 43, ago(60));
    write_file(&fresh.join("debug").join(".cargo-build-lock"), 0, ago(60));

    let json = env.ok(&["status", "--json"]);
    assert!(json.contains("\"empty\""), "{}", json);
    env.ok(&["run"]);
    assert!(
        !old.exists(),
        "old unowned skeleton should be removed fully"
    );
    assert!(
        fresh.join("CACHEDIR.TAG").exists(),
        "fresh skeleton must stay"
    );
}

#[test]
fn removed_unit_keeps_skeleton_so_waiting_cargo_stays_visible() {
    let env = Env::new("keepskel");
    env.janitor_toml("");
    let unit = make_unit(&env, "k1/keepskel000000k", MIB, 8 * DAY);
    env.ok(&["run"]);
    assert_removed(&unit, "idle unit");
    assert!(unit.join("CACHEDIR.TAG").exists(), "skeleton tag must stay");
    assert!(
        unit.join("debug/.cargo-build-lock").exists(),
        "skeleton lock must stay"
    );
}
