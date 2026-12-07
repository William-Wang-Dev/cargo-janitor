# cargo-janitor — design (v0.1, "simple and working")

Keep Rust build output under control **without replacing cargo**. Stock cargo
(1.91+) can put intermediate build files in a central folder through
`build.build-dir`. cargo-janitor sets that up, then watches and trims that
folder on a timer.

```
cargo build (stock) ──► ./target                         final binaries only
        │
        ├──► $CARGO_HOME/janitor/builds/<xx>/<hash>/     big intermediate files  ◄── cargo-janitor run (timer)
        └──► sccache (optional rustc-wrapper)            shared deps, self-limits
```

## Hard rules

- **Zero dependencies.** `[dependencies]` stays empty. Std only (Rust >= 1.89 for
  `File::try_lock`). Hand-rolled arg parsing, tiny TOML line editing, tiny JSON.
- Works as `cargo-janitor <cmd>` and as `cargo janitor <cmd>` (when argv[1] is
  `janitor`, drop it).
- Linux and macOS first-class; Windows must compile and `status`/`run`/`init`
  must work (service install prints instructions instead).
- Never delete anything outside the builds root. Never follow symlinks while
  walking or deleting. Only a directory that contains a `CACHEDIR.TAG` file is a
  build unit.
- Exit code 0 on success, 1 on runtime error, 2 on usage error. Errors go to
  stderr as `cargo-janitor: error: ...`.

## Paths

- `CARGO_HOME`: env `CARGO_HOME`, else `~/.cargo` (`HOME`, or `USERPROFILE` on Windows).
- Cargo config: `$CARGO_HOME/config.toml`.
- Janitor config: `$CARGO_HOME/janitor.toml`.
- Builds root: `$CARGO_HOME/janitor/builds`.
- Index: `$CARGO_HOME/janitor/index.tsv` (lines `build_dir<TAB>workspace_root<TAB>last_seen_unix`).
- Log: `$CARGO_HOME/janitor/janitor.log` (one line per deletion/strip, with unix time, action, path, bytes).
- The build-dir template written by init:
  `{cargo-cache-home}/janitor/builds/{workspace-path-hash}`
  (`{workspace-path-hash}` expands to two levels, e.g. `78/279fdaf8942227`).

## Janitor config (`janitor.toml`)

Flat `key = value` lines, `#` comments. Missing keys use defaults. Unknown keys are ignored.

```toml
max_total = "50GiB"        # all build units together
incremental_idle = "1d"    # strip */incremental after this idle time
remove_idle = "7d"         # remove whole unit after this idle time
recent_protect = "1h"      # size rule never removes units used this recently
min_free_percent = 5       # below this free disk %, remove LRU units regardless of age
scan_roots = ["~"]         # where to look for Cargo workspaces (for owner/orphan detection)
scan_depth = 5
```

Sizes: plain bytes or `B`, `KiB`, `MiB`, `GiB`, `TiB` (also accept `K/M/G/T`, `KB/MB/GB/TB` as binary units). Durations: `s`, `m`, `h`, `d` (e.g. `90m`, `7d`).
`~` at the start of a scan root means the home directory.

## Commands

### `--version` / `-V`
Print `cargo-janitor <version>`.

### `--help` / `-h` / no args
Short usage text listing the commands. Exit 0 for help; no args prints usage and exits 0.

### `init [--dry-run] [--no-sccache] [--force]`
1. Edit `$CARGO_HOME/config.toml` (create it if missing):
   - Ensure a `[build]` table has `build-dir = "{cargo-cache-home}/janitor/builds/{workspace-path-hash}"`.
     If `[build]` exists, insert the key in that table. Else append a new `[build]` table.
     Keep every other line exactly as it was (comments, order, other tables).
   - If `build-dir` is already set to our value: no change.
   - If set to another value: keep it, print a warning containing `build-dir`, unless `--force` (then replace that line).
   - Also handle `build.build-dir = "..."` dotted keys at top level as "already set".
   - If `sccache` is found on `PATH`, `--no-sccache` is not given, and no
     `rustc-wrapper` is set in `[build]`: add `rustc-wrapper = "sccache"` to `[build]`.
   - Before writing over an existing file, copy it to `config.toml.bak-janitor-<unix_secs>`.
   - If nothing changes, print a line containing `already` and write nothing (no backup).
2. Write `$CARGO_HOME/janitor.toml` with the defaults above if it does not exist.
3. Create the builds root.
4. `--dry-run`: print what would change (the new config text), write nothing at all.
5. At the end, print a hint: `cargo-janitor service install` to run it in the background.

### `status [--json]`
Scan the builds root and show:
- Header: builds root, total size, `max_total`, free disk % of the builds root
  filesystem (or `?`), whether `build-dir` is configured in cargo config, whether
  the service is installed, and sccache cache size if its dir exists
  (`SCCACHE_DIR`, else `~/.cache/sccache` on Linux, `~/Library/Caches/Mozilla.sccache` on macOS).
- One row per build unit, biggest first: unit id (`xx/hash`), size (human, e.g.
  `1.2 GiB`), last used (`3h ago`), state, owner workspace path (or `?`).
- States: `busy` (lock held), `orphan` (owner known and its `Cargo.toml` is gone),
  `idle` (older than `incremental_idle`), `ok`.
- `--json`: a single JSON object with keys `builds_root`, `total_bytes`,
  `max_total_bytes`, `free_percent` (number or null), `units` (array of objects
  with `id`, `path`, `bytes`, `last_used_unix`, `state`, `owner` (string or null)).
- `status` refreshes the index (owner discovery) but never deletes anything.

### `run [--dry-run]`
One cleanup pass. Print one line per action and a summary line containing
`freed`. `--dry-run` prints the same actions prefixed with `would` and deletes nothing.

Order:
1. Refresh the index (owner discovery, below).
2. List units. For each: size (sum of regular file sizes), `last_used` = newest
   mtime of any **regular file** inside (directories ignored), owner from the index.
3. Skip every **busy** unit in every rule. A unit is busy if any file named
   `.cargo-build-lock` or `.cargo-lock` directly inside `<unit>/<profile>/` (any
   subdir one level down) or directly in `<unit>/` cannot be locked with a
   non-blocking exclusive `File::try_lock`. Hold the acquired locks while
   deleting that unit, then release.
4. Orphan: owner known and `<owner>/Cargo.toml` missing → remove whole unit
   completely (including tag and lock files).

   **Skeleton rule (all other removals):** removing a unit deletes everything
   except `CACHEDIR.TAG` and the `.cargo-build-lock` / `.cargo-lock` files, so
   a cargo process waiting on that lock still locks a file that is on disk and
   the unit stays visible. A unit whose only regular files are those is a
   *skeleton*: state `empty`, ~0 bytes, never a size/pressure candidate.
   A skeleton with no known owner whose newest file is older than
   `remove_idle` is removed completely (bucket dir too if empty).
   A unit is also recognised without `CACHEDIR.TAG` when
   `<unit>/<profile>/.cargo-build-lock` is a regular file.
5. Idle: `now - last_used > remove_idle` → remove whole unit.
6. Stale incremental: `now - last_used > incremental_idle` → remove every
   directory named `incremental` at depth 1 below the unit's profile dirs
   (`<unit>/<profile>/incremental`). Unit stays.
7. Size budget: while total > `max_total`, remove whole units in LRU order
   (oldest `last_used` first), skipping units used within `recent_protect`.
8. Disk pressure: if free % < `min_free_percent`, remove whole units in LRU
   order (ignoring `recent_protect`), re-checking free % after each, until free
   % >= `min_free_percent` or no candidate is left.
9. Append each action to the log.

Free disk %: env `CARGO_JANITOR_FREE_PERCENT` (a number) overrides measurement
(used by tests). Otherwise on Unix run `df -Pk <builds_root>` and parse the
"Available" and total columns. On failure, free % is unknown and rule 8 is skipped.

Time: `now` is the system clock.

### Owner discovery (index)
- Walk each `scan_roots` entry up to `scan_depth` levels. Skip hidden dirs
  (name starts with `.`), `target`, `node_modules`, and the `$CARGO_HOME` dir.
  Do not follow symlinks.
- A directory with a `Cargo.toml` file is a candidate. Do not descend further
  once a `Cargo.toml` is found (workspace members are found through the root).
- For each candidate run `<cargo> metadata --no-deps --format-version 1 --offline`
  in that dir, where `<cargo>` is env `CARGO` if set, else `cargo`. Inherit the
  environment. Extract `build_directory` and `workspace_root` from the JSON
  (simple string extraction with JSON unescaping of `\\`, `\"`, `\/`, `\uXXXX` is enough).
  Ignore failures.
- Record `build_directory -> workspace_root` in the index with `last_seen = now`.
  Keep existing index entries whose workspace is not found this time (that is
  how orphans stay known after a worktree is deleted).
- Path comparison: compare canonicalized paths when possible, else raw.

### `service install [--dry-run] [--no-enable]` / `service uninstall [--no-enable]`
- Linux: write `$XDG_CONFIG_HOME/systemd/user/` (default `~/.config/systemd/user/`)
  `cargo-janitor.service` (Type=oneshot, `ExecStart=<absolute path of current exe> run`,
  `Nice=10`, `IOSchedulingClass=idle`) and `cargo-janitor.timer`
  (`OnBootSec=5min`, `OnUnitActiveSec=15min`, `Persistent=true`,
  `WantedBy=timers.target`). Then `systemctl --user daemon-reload` and
  `systemctl --user enable --now cargo-janitor.timer` unless `--no-enable`.
  Uninstall: disable (unless `--no-enable`), remove both files.
- macOS: write `~/Library/LaunchAgents/dev.cargo-janitor.plist` with
  `StartInterval` 900 and `ProgramArguments` [exe, `run`]; `launchctl load -w`
  unless `--no-enable`. Uninstall reverses.
- Windows: print the `schtasks /Create /SC MINUTE /MO 15 ...` command; do nothing.
- `--dry-run` prints the files it would write and writes nothing.
- The env var `CARGO_HOME` (if set) is passed into the service
  (`Environment=CARGO_HOME=...` on systemd, `EnvironmentVariables` on launchd).

## Code layout (suggested)

`src/main.rs` (arg parsing, dispatch), `src/config.rs` (janitor.toml + cargo
config editing), `src/scan.rs` (units, sizes, locks, index), `src/clean.rs`
(rules), `src/service.rs`, `src/util.rs` (sizes, durations, human output, JSON).
Unit tests next to the code are welcome. Integration tests in `tests/cli.rs`
are the contract.

## Not in v0.1
Cleaning `./target` folders, sharing one build dir across worktrees (blocked
on stable cargo by the coarse build lock), per-crate GC inside a unit,
notifications, a TUI.
