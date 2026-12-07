# cargo-janitor

Keep Rust build output under control **without replacing cargo**.

Stock Cargo (1.91+) supports placing large intermediate build artifacts in a
central directory via `build.build-dir`, while keeping final binaries in each
project's `./target`. `cargo-janitor` configures that layout, reports disk
usage across workspaces, trims stale or oversized build directories safely, and
installs a background timer so you do not have to think about it.

```text
cargo build (stock) ──► ./target                          final binaries only
        │
        ├──► $CARGO_HOME/janitor/builds/<xx>/<hash>/      intermediate artifacts  ◄── cargo-janitor run (timer)
        └──► sccache (optional rustc-wrapper)             shared compiler cache
```

## Why

- **Zero dependencies**: compiled with Rust's standard library only.
- **Stock Cargo**: no wrapper around `cargo`, no custom toolchain.
- **Safe by design**:
  - Only directories under `$CARGO_HOME/janitor/builds` containing `CACHEDIR.TAG`
    (or an exact-depth `<xx>/<hash>/<profile>/.cargo-build-lock` file) are treated
    as build units.
  - Never deletes outside the builds root and never follows symlinks.
  - Checks Cargo's `.cargo-build-lock` / `.cargo-lock` files with `File::try_lock`
    and skips busy builds. On Unix, locks stay held across the entire deletion;
    on Windows, non-lock artifacts are deleted while locks are held and lock
    handles are released immediately before removing the lock files themselves.
  - Deletes `CACHEDIR.TAG` and lock files last, and retries once after making
    read-only entries owner-writable on `PermissionDenied`; per-unit errors are
    skipped rather than aborting the whole run.

## Requirements

- Rust 1.89+ to build `cargo-janitor`
- Cargo 1.91+ for `build.build-dir` support

## Install

```sh
cargo install --path .
```

`cargo-janitor` can be invoked either directly (`cargo-janitor <cmd>`) or as a
Cargo subcommand (`cargo janitor <cmd>`).

## Quick start

1. Configure `$CARGO_HOME/config.toml` and create `$CARGO_HOME/janitor.toml`:

   ```sh
   cargo-janitor init
   ```

   Pass `--dry-run` to preview edits without writing files, `--no-sccache` to
   skip configuring `sccache` even if it is on `PATH`, or `--force` to replace
   an existing custom `build-dir`. Existing `config.toml` files are backed up to
   `config.toml.bak-janitor-<unix_secs>` (with a numeric suffix if needed) and
   updated atomically via a temporary file in the same directory (preserving
   symlinks).

2. Check current disk usage:

   ```sh
   cargo-janitor status
   cargo-janitor status --json
   ```

3. Run a cleanup pass manually (or preview with `--dry-run`):

   ```sh
   cargo-janitor run --dry-run
   cargo-janitor run
   ```

4. Install a background timer (runs every 15 minutes):

   ```sh
   cargo-janitor service install
   ```

   - **Linux**: writes `cargo-janitor.service` and `cargo-janitor.timer` under
     `$XDG_CONFIG_HOME/systemd/user/` (default `~/.config/systemd/user/`), sets
     `Environment=CARGO=<abs>` (and `CARGO_HOME` if set), and enables the timer
     with `systemctl --user`.
   - **macOS**: writes `~/Library/LaunchAgents/dev.cargo-janitor.plist` with
     `CARGO` (and `CARGO_HOME` if set) in `EnvironmentVariables`, and loads it
     with `launchctl`.
   - **Windows**: prints a `schtasks /Create` command you can run to schedule
     cleanup.

## Configuration (`$CARGO_HOME/janitor.toml`)

Missing keys use defaults; unknown keys are ignored.

```toml
max_total = "50GiB"        # Total size budget across all build units
incremental_idle = "1d"    # Strip */incremental after this idle time
remove_idle = "7d"         # Remove the entire build unit after this idle time
recent_protect = "1h"      # Size budget never removes units used this recently
min_free_percent = 5       # Below this free disk %, remove LRU units regardless of age
scan_roots = ["~"]         # Directories searched for Cargo workspaces (owner/orphan detection)
scan_depth = 5             # Maximum directory depth to search under each scan_root
```

- **Sizes**: plain bytes or binary units (`B`, `K`/`KB`/`KiB`, `M`/`MB`/`MiB`,
  `G`/`GB`/`GiB`, `T`/`TB`/`TiB`).
- **Durations**: `s`, `m`, `h`, `d` (e.g. `90m`, `7d`).
- Leading `~` in `scan_roots` expands to your home directory.

### Cleanup order (`cargo-janitor run`)

1. Refresh workspace ownership index (`$CARGO_HOME/janitor/index.tsv`), at most
   once per hour during `run` (tracked via `index.stamp`; `status` always refreshes).
2. Skip any unit whose Cargo lock file is held (`busy`).
3. **Orphans**: remove units (including empty skeletons) whose known workspace
   `Cargo.toml` no longer exists.
4. **Idle removal**: clean units idle longer than `remove_idle`. All non-orphan
   whole-unit removals (idle, size budget, disk pressure) keep a `CACHEDIR.TAG`
   + lock skeleton (shown as `empty` in `status`) so waiting `cargo` processes
   stay visible; unowned skeletons whose newest file is older than
   `remove_idle` (and not busy) are removed completely, while live-owned
   skeletons stay until orphaned.
5. **Stale incremental**: strip `<unit>/<profile>/incremental` and
   `<unit>/<triple>/<profile>/incremental` for units idle longer than
   `incremental_idle`.
6. **Size budget**: while total size exceeds `max_total`, remove
   least-recently-used non-skeleton units older than `recent_protect`.
7. **Disk pressure**: if free disk space is below `min_free_percent`, remove
   least-recently-used non-skeleton units (ignoring `recent_protect`) until free
   space recovers.
8. Flush actions to `$CARGO_HOME/janitor/janitor.log` and prune empty `<xx>/`
   bucket directories.

## How to undo

1. Remove the background timer:

   ```sh
   cargo-janitor service uninstall
   ```

2. Remove `build-dir` (and `rustc-wrapper = "sccache"`, if added) from
   `$CARGO_HOME/config.toml`, or restore the backup created by `init`
   (`$CARGO_HOME/config.toml.bak-janitor-*`).

3. Optionally delete the cache and configuration:

   ```sh
   rm -rf "${CARGO_HOME:-$HOME/.cargo}/janitor" "${CARGO_HOME:-$HOME/.cargo}/janitor.toml"
   ```

## Limitations (v0.1)

- **Symlink TOCTOU**: although `cargo-janitor` re-checks `symlink_metadata`
  immediately before every `read_dir` and never follows symlinks (and warns and
  skips scanning builds or writing `index.tsv`, `index.stamp`, or
  `janitor.log` if `$CARGO_HOME/janitor` is a symlink), Rust's standard library
  does not expose `openat`/`unlinkat` with `O_NOFOLLOW`, so a narrow TOCTOU
  race remains if a local attacker can concurrently swap directories under
  `$CARGO_HOME/janitor/builds`.
- **Windows locking**: because Windows file locks are mandatory, whole-unit
  deletion on Windows deletes all non-lock files while holding the lock, then
  releases the lock handle immediately before removing the lock file and unit
  directory.
- **Complex TOML in `config.toml`**: `init` refuses to auto-edit `config.toml` if
  it detects multi-line strings (`"""`/`'''`), top-level `build = ...`, quoted
  `["build"]` headers, or quoted `build-dir`/`rustc-wrapper` keys, and instead
  prints manual instructions to add or replace them.
- Does not clean per-project `./target` directories (final artifacts remain there).
- Does not share a single build directory across multiple worktrees (blocked in
  stable Cargo by the coarse build lock).
- Does not perform per-crate garbage collection inside a build unit.
- Free disk percentage measurement uses `df -Pk` on Unix; on Windows, disk
  pressure eviction is skipped unless `CARGO_JANITOR_FREE_PERCENT` is set.
- No desktop notifications or TUI.
